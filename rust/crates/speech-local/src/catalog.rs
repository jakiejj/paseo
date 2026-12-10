//! The local speech model catalog, a port of the TS `sherpa/model-catalog.ts`: the same model ids,
//! release archives, checksums and sizes, and how sherpa-onnx loads each one.

/// How sherpa-onnx loads a speech-to-text model; file names are relative to the model directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SttEngine {
    Transducer {
        encoder: &'static str,
        decoder: &'static str,
        joiner: &'static str,
        tokens: &'static str,
    },
    Whisper {
        encoder: &'static str,
        decoder: &'static str,
        tokens: &'static str,
    },
    SenseVoice {
        model: &'static str,
        tokens: &'static str,
    },
    Dolphin {
        model: &'static str,
        tokens: &'static str,
    },
    NemoCtc {
        model: &'static str,
        tokens: &'static str,
    },
}

/// How sherpa-onnx loads a text-to-speech model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TtsEngine {
    Kokoro {
        model: &'static str,
        voices: &'static str,
        tokens: &'static str,
        data_dir: &'static str,
        /// Multi-language Kokoro models read pronunciations from these instead of espeak alone.
        lexicons: &'static [&'static str],
        dict_dir: Option<&'static str>,
        rule_fsts: &'static [&'static str],
    },
    Kitten {
        model: &'static str,
        voices: &'static str,
        tokens: &'static str,
        data_dir: &'static str,
    },
    Vits {
        model: &'static str,
        tokens: &'static str,
        data_dir: &'static str,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Engine {
    Stt(SttEngine),
    Tts(TtsEngine),
}

/// Speech-to-text or text-to-speech, as the speech settings sites and the wire `kind` name them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelKind {
    Stt,
    Tts,
}

impl ModelKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ModelKind::Stt => "stt",
            ModelKind::Tts => "tts",
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ModelSpec {
    pub id: &'static str,
    pub label: &'static str,
    /// One user-facing sentence shown before download.
    pub description: &'static str,
    /// BCP 47 tags the model transcribes or speaks.
    pub languages: &'static [&'static str],
    /// Exact size of the release archive; the downloader rejects any other size.
    pub download_size_bytes: u64,
    pub sha256: &'static str,
    /// `asr-models` or `tts-models`: the sherpa-onnx release tag the archive is under.
    release: &'static str,
    /// The archive name; it extracts to a directory of the same name.
    pub extracted_dir: &'static str,
    pub engine: Engine,
    /// The model a site uses when the settings name none.
    pub is_default: bool,
}

impl ModelSpec {
    pub fn kind(&self) -> ModelKind {
        match self.engine {
            Engine::Stt(_) => ModelKind::Stt,
            Engine::Tts(_) => ModelKind::Tts,
        }
    }

    pub fn archive_url(&self) -> String {
        format!(
            "https://github.com/k2-fsa/sherpa-onnx/releases/download/{}/{}.tar.bz2",
            self.release, self.extracted_dir
        )
    }

    pub fn archive_name(&self) -> String {
        format!("{}.tar.bz2", self.extracted_dir)
    }

    /// Every file and directory that must exist for the model to count as installed.
    pub fn required_files(&self) -> Vec<&'static str> {
        match self.engine {
            Engine::Stt(SttEngine::Transducer {
                encoder,
                decoder,
                joiner,
                tokens,
            }) => vec![encoder, decoder, joiner, tokens],
            Engine::Stt(SttEngine::Whisper {
                encoder,
                decoder,
                tokens,
            }) => vec![encoder, decoder, tokens],
            Engine::Stt(
                SttEngine::SenseVoice { model, tokens }
                | SttEngine::Dolphin { model, tokens }
                | SttEngine::NemoCtc { model, tokens },
            ) => vec![model, tokens],
            Engine::Tts(TtsEngine::Kokoro {
                model,
                voices,
                tokens,
                data_dir,
                lexicons,
                dict_dir,
                rule_fsts,
            }) => {
                let mut files = vec![model, voices, tokens, data_dir];
                files.extend_from_slice(lexicons);
                files.extend(dict_dir);
                files.extend_from_slice(rule_fsts);
                files
            }
            Engine::Tts(TtsEngine::Kitten {
                model,
                voices,
                tokens,
                data_dir,
            }) => vec![model, voices, tokens, data_dir],
            Engine::Tts(TtsEngine::Vits {
                model,
                tokens,
                data_dir,
            }) => vec![model, tokens, data_dir],
        }
    }
}

const PARAKEET_INT8: Engine = Engine::Stt(SttEngine::Transducer {
    encoder: "encoder.int8.onnx",
    decoder: "decoder.int8.onnx",
    joiner: "joiner.int8.onnx",
    tokens: "tokens.txt",
});

const fn whisper(encoder: &'static str, decoder: &'static str, tokens: &'static str) -> Engine {
    Engine::Stt(SttEngine::Whisper {
        encoder,
        decoder,
        tokens,
    })
}

const fn piper(model: &'static str) -> Engine {
    Engine::Tts(TtsEngine::Vits {
        model,
        tokens: "tokens.txt",
        data_dir: "espeak-ng-data",
    })
}

const fn kokoro(model: &'static str) -> Engine {
    Engine::Tts(TtsEngine::Kokoro {
        model,
        voices: "voices.bin",
        tokens: "tokens.txt",
        data_dir: "espeak-ng-data",
        lexicons: &[],
        dict_dir: None,
        rule_fsts: &[],
    })
}

/// Parakeet TDT v3 transcribes these 25 European languages and detects which one is spoken.
const PARAKEET_V3_LANGUAGES: &[&str] = &[
    "bg", "hr", "cs", "da", "nl", "en", "et", "fi", "fr", "de", "el", "hu", "it", "lv", "lt", "mt",
    "pl", "pt", "ro", "sk", "sl", "es", "sv", "ru", "uk",
];

/// The 99 languages multilingual Whisper models transcribe.
const WHISPER_LANGUAGES: &[&str] = &[
    "en", "zh", "de", "es", "ru", "ko", "fr", "ja", "pt", "tr", "pl", "ca", "nl", "ar", "sv", "it",
    "id", "hi", "fi", "vi", "he", "uk", "el", "ms", "cs", "ro", "da", "hu", "ta", "no", "th", "ur",
    "hr", "bg", "lt", "la", "mi", "ml", "cy", "sk", "te", "fa", "lv", "bn", "sr", "az", "sl", "kn",
    "et", "mk", "br", "eu", "is", "hy", "ne", "mn", "bs", "kk", "sq", "sw", "gl", "mr", "pa", "si",
    "km", "sn", "yo", "so", "af", "oc", "ka", "be", "tg", "sd", "gu", "am", "yi", "lo", "uz", "fo",
    "ht", "ps", "tk", "nn", "mt", "sa", "lb", "my", "bo", "tl", "mg", "as", "tt", "haw", "ln",
    "ha", "ba", "jv", "su",
];

/// Whisper's languages and Cantonese.
const WHISPER_TURBO_LANGUAGES: &[&str] = &[
    "en", "zh", "de", "es", "ru", "ko", "fr", "ja", "pt", "tr", "pl", "ca", "nl", "ar", "sv", "it",
    "id", "hi", "fi", "vi", "he", "uk", "el", "ms", "cs", "ro", "da", "hu", "ta", "no", "th", "ur",
    "hr", "bg", "lt", "la", "mi", "ml", "cy", "sk", "te", "fa", "lv", "bn", "sr", "az", "sl", "kn",
    "et", "mk", "br", "eu", "is", "hy", "ne", "mn", "bs", "kk", "sq", "sw", "gl", "mr", "pa", "si",
    "km", "sn", "yo", "so", "af", "oc", "ka", "be", "tg", "sd", "gu", "am", "yi", "lo", "uz", "fo",
    "ht", "ps", "tk", "nn", "mt", "sa", "lb", "my", "bo", "tl", "mg", "as", "tt", "haw", "ln",
    "ha", "ba", "jv", "su", "yue",
];

/// Dolphin's 40 Eastern languages; it also covers 22 Chinese dialects under `zh`.
const DOLPHIN_LANGUAGES: &[&str] = &[
    "zh", "ja", "th", "ru", "ko", "id", "vi", "yue", "hi", "ur", "ms", "uz", "ar", "fa", "bn",
    "ta", "te", "ug", "gu", "my", "tl", "kk", "or", "ne", "mn", "km", "jv", "lo", "si", "fil",
    "ps", "pa", "kab", "ba", "ks", "tg", "su", "mr", "ky", "az",
];

const ASR: &str = "asr-models";
const TTS: &str = "tts-models";

pub const CATALOG: &[ModelSpec] = &[
    ModelSpec {
        id: "parakeet-tdt-0.6b-v2-int8",
        label: "Parakeet v2",
        description: "Accurate English transcription that runs well on a laptop CPU.",
        languages: &["en"],
        download_size_bytes: 482_440_461,
        sha256: "6fc4426b54aa549a0019b8a75b8dea59164e71790a37ac56a045ad57f915f714",
        release: ASR,
        extracted_dir: "sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8",
        engine: PARAKEET_INT8,
        is_default: true,
    },
    ModelSpec {
        id: "parakeet-tdt-110m-en-int8",
        label: "Parakeet Small",
        description: "Small, fast English model with punctuation. A quick download for any laptop.",
        languages: &["en"],
        download_size_bytes: 108_035_095,
        sha256: "f628312e9fdf8686374cb01a69425c41732529d540860311f16f37cbc32cfe9b",
        release: ASR,
        extracted_dir: "sherpa-onnx-nemo-parakeet_tdt_transducer_110m-en-36000-int8",
        engine: PARAKEET_INT8,
        is_default: false,
    },
    ModelSpec {
        id: "parakeet-tdt-0.6b-v3-int8",
        label: "Parakeet v3",
        description: "Parakeet for 25 European languages, detecting which one you speak.",
        languages: PARAKEET_V3_LANGUAGES,
        download_size_bytes: 487_211_443,
        sha256: "1495e91b59d7fc53ddca91f3431758ec99f8fa253fdb0e1e851be0f72b14b0f9",
        release: ASR,
        extracted_dir: "sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8",
        engine: PARAKEET_INT8,
        is_default: false,
    },
    ModelSpec {
        id: "whisper-tiny-en",
        label: "Whisper Tiny (English)",
        description: "Small English Whisper model. Quick to download, less accurate than Parakeet.",
        languages: &["en"],
        download_size_bytes: 118_071_777,
        sha256: "2bd6cf965c8bb3e068ef9fa2191387ee63a9dfa2a4e37582a8109641c20005dd",
        release: ASR,
        extracted_dir: "sherpa-onnx-whisper-tiny.en",
        engine: whisper(
            "tiny.en-encoder.int8.onnx",
            "tiny.en-decoder.int8.onnx",
            "tiny.en-tokens.txt",
        ),
        is_default: false,
    },
    ModelSpec {
        id: "whisper-base",
        label: "Whisper Base",
        description: "Compact Whisper model for 99 languages, detecting which one you speak.",
        languages: WHISPER_LANGUAGES,
        download_size_bytes: 207_557_382,
        sha256: "911b2083efd7c0dca2ac3b358b75222660dc09fb716d64fbfc417ba6c99ff3de",
        release: ASR,
        extracted_dir: "sherpa-onnx-whisper-base",
        engine: whisper(
            "base-encoder.int8.onnx",
            "base-decoder.int8.onnx",
            "base-tokens.txt",
        ),
        is_default: false,
    },
    ModelSpec {
        id: "whisper-turbo",
        label: "Whisper Turbo",
        description: "Whisper's most accurate model for 99 languages and Cantonese. Slower on a CPU.",
        languages: WHISPER_TURBO_LANGUAGES,
        download_size_bytes: 563_790_207,
        sha256: "b11acbbcd660b44a8e0df33724feb5aaa709cf65668f2823d59f656312544f22",
        release: ASR,
        extracted_dir: "sherpa-onnx-whisper-turbo",
        engine: whisper(
            "turbo-encoder.int8.onnx",
            "turbo-decoder.int8.onnx",
            "turbo-tokens.txt",
        ),
        is_default: false,
    },
    ModelSpec {
        id: "sense-voice-int8",
        label: "SenseVoice",
        description: "Chinese, Cantonese, English, Japanese and Korean, detecting which one you speak.",
        languages: &["zh", "yue", "en", "ja", "ko"],
        download_size_bytes: 165_783_878,
        sha256: "7305f7905bfcf77fa0b39388a313f3da35c68d971661a65475b56fb2162c8e63",
        release: ASR,
        extracted_dir: "sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2025-09-09",
        engine: Engine::Stt(SttEngine::SenseVoice {
            model: "model.int8.onnx",
            tokens: "tokens.txt",
        }),
        is_default: false,
    },
    ModelSpec {
        id: "dolphin-base-int8",
        label: "Dolphin",
        description: "Small model for 40 Asian and Middle Eastern languages and Chinese dialects.",
        languages: DOLPHIN_LANGUAGES,
        download_size_bytes: 80_671_385,
        sha256: "6f23da2303c3c2e5fa6445c450fa2a7133cd57e3da070ae5f97ab9e0dfbb4a54",
        release: ASR,
        extracted_dir: "sherpa-onnx-dolphin-base-ctc-multi-lang-int8-2025-04-02",
        engine: Engine::Stt(SttEngine::Dolphin {
            model: "model.int8.onnx",
            tokens: "tokens.txt",
        }),
        is_default: false,
    },
    ModelSpec {
        id: "giga-am-v3-ru",
        label: "GigaAM v3 (Russian)",
        description: "Russian transcription with punctuation.",
        languages: &["ru"],
        download_size_bytes: 170_197_019,
        sha256: "f9620a0099019c6afcee26525ef9ed3297fa50dd5691c1902af0c948fc1a470b",
        release: ASR,
        extracted_dir: "sherpa-onnx-nemo-transducer-punct-giga-am-v3-russian-2025-12-16",
        engine: Engine::Stt(SttEngine::Transducer {
            encoder: "encoder.int8.onnx",
            decoder: "decoder.onnx",
            joiner: "joiner.onnx",
            tokens: "tokens.txt",
        }),
        is_default: false,
    },
    ModelSpec {
        id: "parakeet-tdt-ctc-0.6b-ja-int8",
        label: "Parakeet (Japanese)",
        description: "Japanese transcription with punctuation.",
        languages: &["ja"],
        download_size_bytes: 489_389_564,
        sha256: "4b0a800ef29f4f4c8667339bf6f60d5bfdc2852ddc9dc5741aea65b6f8d1306b",
        release: ASR,
        extracted_dir: "sherpa-onnx-nemo-parakeet-tdt_ctc-0.6b-ja-35000-int8",
        engine: Engine::Stt(SttEngine::NemoCtc {
            model: "model.int8.onnx",
            tokens: "tokens.txt",
        }),
        is_default: false,
    },
    ModelSpec {
        id: "kokoro-en-v0_19",
        label: "Kokoro (English)",
        description: "Natural-sounding English voice for voice mode replies.",
        languages: &["en"],
        download_size_bytes: 319_625_534,
        sha256: "912804855a04745fa77a30be545b3f9a5d15c4d66db00b88cbcd4921df605ac7",
        release: TTS,
        extracted_dir: "kokoro-en-v0_19",
        engine: kokoro("model.onnx"),
        is_default: true,
    },
    ModelSpec {
        id: "kokoro-int8-en-v0_19",
        label: "Kokoro Lite (English)",
        description: "The same Kokoro English voices, quantized to a third of the download.",
        languages: &["en"],
        download_size_bytes: 103_248_205,
        sha256: "c9f0dd393615805b0bab050c340834d5e684e732aec91c0e860cd30e982c08bd",
        release: TTS,
        extracted_dir: "kokoro-int8-en-v0_19",
        engine: kokoro("model.int8.onnx"),
        is_default: false,
    },
    ModelSpec {
        id: "kokoro-int8-multi-lang-v1_1",
        label: "Kokoro (Chinese and English)",
        description: "Kokoro voices that speak both Mandarin Chinese and English.",
        languages: &["zh", "en"],
        download_size_bytes: 147_052_523,
        sha256: "259c9c8bc906d6078e4e0570421885dabb68b539c2f970fcbb890a58eeaf3e9c",
        release: TTS,
        extracted_dir: "kokoro-int8-multi-lang-v1_1",
        engine: Engine::Tts(TtsEngine::Kokoro {
            model: "model.int8.onnx",
            voices: "voices.bin",
            tokens: "tokens.txt",
            data_dir: "espeak-ng-data",
            lexicons: &["lexicon-us-en.txt", "lexicon-zh.txt"],
            dict_dir: Some("dict"),
            rule_fsts: &["date-zh.fst", "phone-zh.fst", "number-zh.fst"],
        }),
        is_default: false,
    },
    ModelSpec {
        id: "kitten-nano-en-v0_2-fp16",
        label: "Kitten Nano (English)",
        description: "Tiny, very fast English voice.",
        languages: &["en"],
        download_size_bytes: 26_586_708,
        sha256: "0345a8a2f4a710cb8f7912c9a731ded8b3e1e69b33a871efa95c2e64651518fe",
        release: TTS,
        extracted_dir: "kitten-nano-en-v0_2-fp16",
        engine: Engine::Tts(TtsEngine::Kitten {
            model: "model.fp16.onnx",
            voices: "voices.bin",
            tokens: "tokens.txt",
            data_dir: "espeak-ng-data",
        }),
        is_default: false,
    },
    ModelSpec {
        id: "piper-en-us-libritts-r",
        label: "Piper LibriTTS (US English)",
        description: "Lightweight American English voice.",
        languages: &["en-US"],
        download_size_bytes: 23_398_348,
        sha256: "7e4552e239988f4896872822b56e99e0e9e00958164e3f6bdf5ee14391fbe829",
        release: TTS,
        extracted_dir: "vits-piper-en_US-libritts_r-medium-int8",
        engine: piper("en_US-libritts_r-medium.onnx"),
        is_default: false,
    },
    ModelSpec {
        id: "piper-en-gb-alba",
        label: "Piper Alba (British English)",
        description: "Lightweight British English voice.",
        languages: &["en-GB"],
        download_size_bytes: 21_104_326,
        sha256: "f7581d123ae977f64f3032bb247d4deeac8440e881d918d36fdd36d8f1030fb7",
        release: TTS,
        extracted_dir: "vits-piper-en_GB-alba-medium-int8",
        engine: piper("en_GB-alba-medium.onnx"),
        is_default: false,
    },
    ModelSpec {
        id: "piper-de-thorsten",
        label: "Piper Thorsten (German)",
        description: "Lightweight German voice.",
        languages: &["de"],
        download_size_bytes: 20_949_833,
        sha256: "07e240b7b9c1fc9211d5a69512f8cbe11b3286c2ed79c15c076ac6ed427fdf13",
        release: TTS,
        extracted_dir: "vits-piper-de_DE-thorsten-medium-int8",
        engine: piper("de_DE-thorsten-medium.onnx"),
        is_default: false,
    },
    ModelSpec {
        id: "piper-fr-siwis",
        label: "Piper Siwis (French)",
        description: "Lightweight French voice.",
        languages: &["fr"],
        download_size_bytes: 20_914_888,
        sha256: "3909cff9b3cfd4820c66aa13bf554315c82e34899c161f0b446ece372bc4b5ec",
        release: TTS,
        extracted_dir: "vits-piper-fr_FR-siwis-medium-int8",
        engine: piper("fr_FR-siwis-medium.onnx"),
        is_default: false,
    },
    ModelSpec {
        id: "piper-es-davefx",
        label: "Piper Davefx (Spanish)",
        description: "Lightweight Spanish voice.",
        languages: &["es"],
        download_size_bytes: 21_171_632,
        sha256: "8bb8ac1cefb727caec9bd9c6c3185c673c8b42c53bd29bb25d5a7715dac37125",
        release: TTS,
        extracted_dir: "vits-piper-es_ES-davefx-medium-int8",
        engine: piper("es_ES-davefx-medium.onnx"),
        is_default: false,
    },
];

/// A catalog model by id. Ids match case-insensitively after trimming, as the TS schema does.
pub fn get(id: &str) -> Option<&'static ModelSpec> {
    let id = id.trim();
    CATALOG.iter().find(|m| m.id.eq_ignore_ascii_case(id))
}

/// A catalog model of `kind` by id.
pub fn get_kind(id: &str, kind: ModelKind) -> Option<&'static ModelSpec> {
    get(id).filter(|m| m.kind() == kind)
}

/// The model a site uses when the settings name none.
pub fn default_model(kind: ModelKind) -> &'static ModelSpec {
    CATALOG
        .iter()
        .find(|m| m.is_default && m.kind() == kind)
        .unwrap_or(&CATALOG[0])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_ts() {
        assert_eq!(
            default_model(ModelKind::Stt).id,
            "parakeet-tdt-0.6b-v2-int8"
        );
        assert_eq!(default_model(ModelKind::Tts).id, "kokoro-en-v0_19");
    }

    #[test]
    fn ids_are_unique_and_lookups_ignore_case() {
        let mut ids: Vec<_> = CATALOG.iter().map(|m| m.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), CATALOG.len());
        assert_eq!(get(" Whisper-Base ").map(|m| m.id), Some("whisper-base"));
        assert!(get_kind("whisper-base", ModelKind::Tts).is_none());
        assert_eq!(WHISPER_LANGUAGES.len(), 99);
        assert_eq!(WHISPER_TURBO_LANGUAGES.len(), 100);
    }

    #[test]
    fn required_files_name_every_engine_path() {
        let multi = get("kokoro-int8-multi-lang-v1_1").map(ModelSpec::required_files);
        assert_eq!(
            multi,
            Some(vec![
                "model.int8.onnx",
                "voices.bin",
                "tokens.txt",
                "espeak-ng-data",
                "lexicon-us-en.txt",
                "lexicon-zh.txt",
                "dict",
                "date-zh.fst",
                "phone-zh.fst",
                "number-zh.fst",
            ])
        );
        let whisper = get("whisper-tiny-en").map(|m| m.archive_url());
        assert_eq!(
            whisper.as_deref(),
            Some(
                "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-whisper-tiny.en.tar.bz2"
            )
        );
    }
}
