//! Speech settings and readiness: the TS `speech-settings.ts`, `speech-config-resolver.ts` and
//! `speech-runtime.ts` readiness rules, over the same `features.dictation` and
//! `features.voiceMode` trees and environment variables. The trees are kept in `kv`
//! (`speech.settings`), API keys in the secret store.
//!
//! Every voice mode part defaults to the `local` engine, as in TS. Dictation defaults to `groq`
//! on the host's Groq key (a fork choice, see [`DEFAULT_DICTATION_STT_PROVIDER`]); config.toml
//! `[dictation]` supplies its endpoint. An engine that runs downloaded models names the model each
//! site needs ([`SpeechEngine::model_for`]); while dictation or voice mode uses it, a missing one
//! downloads in the background and readiness reports it (`speech-runtime.ts`).

use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use paseo_core::secrets::SecretStore;
use paseo_core::{ApiError, ApiResult, internal};
use paseo_plugin::{
    SpeechEngine, SpeechModels, SpeechPart, SpeechSite, SpeechToText, TextToSpeech, TurnDetector,
    openai_endpoint,
};
use serde_json::{Map, Value, json};

const SETTINGS_KEY: &str = "speech.settings";
/// Voice mode is opt-in, as in TS (`VOICE_MODE_ENABLED_BY_DEFAULT`).
const VOICE_MODE_ENABLED_BY_DEFAULT: bool = false;
/// Every site defaults to the `local` engine (sherpa-onnx models, no key), as in TS.
const DEFAULT_TURN_PROVIDER: &str = "local";
const DEFAULT_STT_PROVIDER: &str = "local";
const DEFAULT_TTS_PROVIDER: &str = "local";
// FORK(dictation-groq-default): TS defaults dictation to `local`. Hosts here dictate with one
// Groq key for dictation and voice mode, so dictation keeps Groq until someone picks another.
const DEFAULT_DICTATION_STT_PROVIDER: &str = "groq";
/// Dictation is on unless turned off, as in TS (`DICTATION_ENABLED_BY_DEFAULT`).
const DICTATION_ENABLED_BY_DEFAULT: bool = true;
const DEFAULT_LANGUAGE: &str = "en";
const DICTATION_SOURCE: &str = "config.toml [dictation]";
pub const DICTATION_OFF: &str = "Dictation is off. Turn it on in Settings > Voice.";

/// A settings site: `features.dictation.stt`, `features.voiceMode.stt` or `features.voiceMode.tts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Dictation,
    Stt,
    Tts,
}

impl Kind {
    const ALL: [Kind; 3] = [Kind::Dictation, Kind::Stt, Kind::Tts];

    /// The site's field in its feature tree.
    fn key(self) -> &'static str {
        match self {
            Kind::Dictation | Kind::Stt => "stt",
            Kind::Tts => "tts",
        }
    }
    /// The feature tree the site is in.
    fn feature(self) -> &'static str {
        match self {
            Kind::Dictation => "dictation",
            Kind::Stt | Kind::Tts => "voiceMode",
        }
    }
    fn path(self) -> String {
        format!("features.{}.{}", self.feature(), self.key())
    }
    fn is_stt(self) -> bool {
        self != Kind::Tts
    }
    fn default_provider(self) -> &'static str {
        match self {
            Kind::Dictation => DEFAULT_DICTATION_STT_PROVIDER,
            Kind::Stt => DEFAULT_STT_PROVIDER,
            Kind::Tts => DEFAULT_TTS_PROVIDER,
        }
    }
    fn secret(self) -> &'static str {
        match self {
            Kind::Dictation => "speech.dictation.stt.api_key",
            Kind::Stt => "speech.voice_mode.stt.api_key",
            Kind::Tts => "speech.voice_mode.tts.api_key",
        }
    }
    fn env_provider(self) -> &'static str {
        match self {
            Kind::Dictation => "PASEO_DICTATION_STT_PROVIDER",
            Kind::Stt => "PASEO_VOICE_STT_PROVIDER",
            Kind::Tts => "PASEO_VOICE_TTS_PROVIDER",
        }
    }
    fn env_local_model(self) -> &'static str {
        match self {
            Kind::Dictation => "PASEO_DICTATION_LOCAL_STT_MODEL",
            Kind::Stt => "PASEO_VOICE_LOCAL_STT_MODEL",
            Kind::Tts => "PASEO_VOICE_LOCAL_TTS_MODEL",
        }
    }
    fn env_language(self) -> &'static [&'static str] {
        match self {
            Kind::Dictation => &["PASEO_DICTATION_LANGUAGE"],
            Kind::Stt | Kind::Tts => &["PASEO_VOICE_LANGUAGE", "PASEO_DICTATION_LANGUAGE"],
        }
    }
    /// `STT` or `TTS`, in the OpenAI variable names (`OPENAI_STT_API_KEY`, `STT_MODEL`).
    fn openai_env(self) -> &'static str {
        if self.is_stt() { "STT" } else { "TTS" }
    }
    fn part(self) -> SpeechPart {
        if self.is_stt() {
            SpeechPart::SpeechToText
        } else {
            SpeechPart::TextToSpeech
        }
    }
}

/// Dictation's Groq endpoint from config.toml `[dictation]`. A field set there (not left at its
/// default) wins over the stored site and shows as an override.
#[derive(Debug, Clone)]
pub struct DictationInfo {
    pub model: String,
    pub url: String,
    pub model_set: bool,
    pub url_set: bool,
}

/// How dictation transcribes now, from `features.dictation`.
pub enum DictationRoute {
    Off,
    /// Groq's `/audio/transcriptions` on the host's Groq key (`None`: this host has none).
    Groq {
        url: String,
        model: String,
        key: Option<String>,
        language: Option<String>,
    },
    /// Another engine's speech-to-text (`None`: it cannot run with these settings).
    Engine {
        provider: String,
        stt: Option<Arc<dyn SpeechToText>>,
        language: Option<String>,
    },
}

/// One readiness state (`SpeechReadinessState`).
#[derive(Debug, Clone, PartialEq)]
pub struct State {
    pub enabled: bool,
    pub available: bool,
    pub reason_code: &'static str,
    pub message: String,
    pub retryable: bool,
    pub missing_model_ids: Vec<String>,
}

impl State {
    fn new(enabled: bool, available: bool, reason_code: &'static str, message: &str) -> Self {
        Self {
            enabled,
            available,
            reason_code,
            message: message.into(),
            retryable: false,
            missing_model_ids: Vec::new(),
        }
    }

    pub fn to_json(&self) -> Value {
        json!({
            "enabled": self.enabled,
            "available": self.available,
            "reasonCode": self.reason_code,
            "message": self.message,
            "retryable": self.retryable,
            "missingModelIds": self.missing_model_ids,
        })
    }
}

/// The background download of missing models (`speech-runtime.ts`).
#[derive(Debug, Clone, Default)]
struct Download {
    in_progress: bool,
    error: Option<String>,
}

/// `SpeechReadinessSnapshot`, with the engines voice mode would run with now.
pub struct Readiness {
    pub services: Services,
    pub voice: State,
    pub dictation: State,
    pub feature: State,
    pub required: Vec<String>,
    pub missing: Vec<String>,
    download: Download,
}

impl Readiness {
    /// Why voice mode cannot start, in the TS order (`resolveVoiceFeatureUnavailableContext`).
    pub fn voice_unavailable(&self) -> Option<&State> {
        if !self.voice.enabled {
            return Some(&self.voice);
        }
        if !self.feature.available {
            return Some(&self.feature);
        }
        (!self.voice.available).then_some(&self.voice)
    }

    pub fn to_json(&self) -> Value {
        json!({
            "generatedAt": jiff::Timestamp::now().to_string(),
            "requiredLocalModelIds": self.required,
            "missingLocalModelIds": self.missing,
            "download": {"inProgress": self.download.in_progress, "error": self.download.error},
            "realtimeVoice": self.voice.to_json(),
            "dictation": self.dictation.to_json(),
            "voiceFeature": self.feature.to_json(),
        })
    }
}

fn join_ids(ids: &[String]) -> String {
    if ids.is_empty() {
        "none".into()
    } else {
        ids.join(", ")
    }
}

/// `buildVoiceFeatureReadiness`.
fn feature_state(
    voice: &State,
    dictation: &State,
    missing: &[String],
    download: &Download,
) -> State {
    if !voice.enabled && !dictation.enabled {
        return State::new(
            false,
            false,
            "disabled",
            "Voice features are disabled in daemon config.",
        );
    }
    if missing.is_empty() {
        return State::new(true, true, "ready", "Voice features are ready.");
    }
    let ids = join_ids(missing);
    let (reason, message, retryable) = if download.in_progress {
        (
            "model_download_in_progress",
            format!(
                "Voice features are unavailable while models download in the background ({ids})."
            ),
            true,
        )
    } else if let Some(e) = &download.error {
        (
            "model_download_failed",
            format!("Voice features are unavailable: model download failed ({e})."),
            false,
        )
    } else {
        (
            "models_missing",
            format!("Voice features are unavailable: missing local models ({ids})."),
            true,
        )
    };
    State {
        enabled: true,
        available: false,
        reason_code: reason,
        message,
        retryable,
        missing_model_ids: missing.to_vec(),
    }
}

/// The engines voice mode runs with, resolved from the settings now.
#[derive(Clone, Default)]
pub struct Services {
    pub turn: Option<Arc<dyn TurnDetector>>,
    pub stt: Option<Arc<dyn SpeechToText>>,
    pub tts: Option<Arc<dyn TextToSpeech>>,
    pub language: String,
    pub enabled: bool,
}

/// Reads the host's Groq key.
pub type GroqKey = Arc<dyn Fn() -> Option<String> + Send + Sync>;

/// `groq` sites use the host's Groq key, not one of their own.
const GROQ_KEY_ERROR: &str =
    "Groq speech uses this host's Groq key; set it where the dictation key is set";

pub struct Settings {
    db: paseo_core::db::Db,
    secrets: Arc<dyn SecretStore>,
    engines: Vec<Arc<dyn SpeechEngine>>,
    env: HashMap<String, String>,
    dictation: DictationInfo,
    /// The host's Groq key (config.toml or `groq.key.set`), read when an engine is built.
    groq_key: GroqKey,
    /// The stored `features` tree, without API keys.
    stored: Mutex<Value>,
    /// Stored API keys by [`Kind::secret`].
    keys: Mutex<HashMap<&'static str, String>>,
    download: Mutex<Download>,
}

fn obj(v: Option<&Value>) -> Map<String, Value> {
    v.and_then(Value::as_object).cloned().unwrap_or_default()
}

fn flag(v: &str) -> Option<bool> {
    match v.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "y" | "on" => Some(true),
        "0" | "false" | "no" | "n" | "off" => Some(false),
        _ => None,
    }
}

impl Settings {
    pub async fn load(
        db: paseo_core::db::Db,
        secrets: Arc<dyn SecretStore>,
        engines: Vec<Arc<dyn SpeechEngine>>,
        env: HashMap<String, String>,
        dictation: DictationInfo,
        groq_key: GroqKey,
    ) -> anyhow::Result<Self> {
        let stored = db
            .kv_get(SETTINGS_KEY)
            .await?
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}));
        let mut keys = HashMap::new();
        for kind in Kind::ALL {
            match secrets.get(kind.secret()).await {
                Ok(Some(k)) if !k.trim().is_empty() => {
                    keys.insert(kind.secret(), k);
                }
                Ok(_) => {}
                Err(e) => tracing::warn!("speech key {} unreadable: {e:#}", kind.secret()),
            }
        }
        Ok(Self {
            db,
            secrets,
            engines,
            env,
            dictation,
            groq_key,
            stored: Mutex::new(stored),
            keys: Mutex::new(keys),
            download: Mutex::new(Download::default()),
        })
    }

    fn env(&self, name: &str) -> Option<&str> {
        self.env
            .get(name)
            .map(|v| v.trim())
            .filter(|v| !v.is_empty())
    }

    fn first_env<'a>(&'a self, names: &[&'a str]) -> Option<(&'a str, &'a str)> {
        names.iter().find_map(|n| self.env(n).map(|v| (*n, v)))
    }

    fn tree(&self, feature: &str) -> Map<String, Value> {
        obj(paseo_core::lock(&self.stored).get(feature))
    }

    fn voice_mode(&self) -> Map<String, Value> {
        self.tree("voiceMode")
    }

    pub fn dictation_enabled(&self) -> bool {
        self.enabled_flag(
            "PASEO_DICTATION_ENABLED",
            "dictation",
            DICTATION_ENABLED_BY_DEFAULT,
        )
    }

    /// `resolveOptionalBooleanFlag`: a set variable wins, and one it cannot read gives `default`.
    fn enabled_flag(&self, env: &str, feature: &str, default: bool) -> bool {
        match self.env(env) {
            Some(v) => flag(v).unwrap_or(default),
            None => self
                .tree(feature)
                .get("enabled")
                .and_then(Value::as_bool)
                .unwrap_or(default),
        }
    }

    fn enabled(&self, kind: Kind) -> bool {
        match kind {
            Kind::Dictation => self.dictation_enabled(),
            Kind::Stt | Kind::Tts => self.voice_enabled(),
        }
    }

    pub fn voice_enabled(&self) -> bool {
        self.enabled_flag(
            "PASEO_VOICE_MODE_ENABLED",
            "voiceMode",
            VOICE_MODE_ENABLED_BY_DEFAULT,
        )
    }

    fn provider(&self, kind: Kind) -> String {
        let stored = self.tree(kind.feature());
        self.env(kind.env_provider())
            .map(|p| p.to_ascii_lowercase())
            .or_else(|| {
                obj(stored.get(kind.key()))
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| kind.default_provider().into())
    }

    fn turn_provider(&self) -> String {
        let stored = self.voice_mode();
        self.env("PASEO_VOICE_TURN_DETECTION_PROVIDER")
            .map(|p| p.to_ascii_lowercase())
            .or_else(|| {
                obj(stored.get("turnDetection"))
                    .get("provider")
                    .and_then(Value::as_str)
                    .map(str::to_string)
            })
            .unwrap_or_else(|| DEFAULT_TURN_PROVIDER.into())
    }

    /// The stored fields of a site when it is for `provider`.
    fn stored_site(&self, kind: Kind, provider: &str) -> Map<String, Value> {
        let site = obj(self.tree(kind.feature()).get(kind.key()));
        if site.get("provider").and_then(Value::as_str) == Some(provider) {
            site
        } else {
            Map::new()
        }
    }

    fn stored_key(&self, kind: Kind) -> Option<String> {
        paseo_core::lock(&self.keys).get(kind.secret()).cloned()
    }

    /// The site an engine is built from: stored fields with the TS environment precedence.
    pub fn site(&self, kind: Kind) -> (String, SpeechSite) {
        let provider = self.provider(kind);
        let site = self.site_for(kind, &provider);
        (provider, site)
    }

    /// Where an `openai` site sends requests and with which key (`resolveOpenAiEndpoint`). The
    /// host's own OpenAI key never goes to a custom URL saved in the settings.
    fn openai_endpoint(
        &self,
        kind: Kind,
        stored_key: Option<String>,
        stored_url: Option<&str>,
    ) -> OpenAiSite {
        let k = kind.openai_env();
        let stored_url = stored_url.map(str::trim).filter(|url| !url.is_empty());
        let env = |names: [&str; 2]| {
            self.first_env(&names)
                .map(|(name, value)| (name.to_string(), value.to_string()))
        };
        let env_url = match stored_url {
            Some(_) => None,
            None => env([&format!("OPENAI_{k}_BASE_URL"), "OPENAI_BASE_URL"]),
        };
        let env_key = if stored_key.is_none() && openai_endpoint::is_official(stored_url) {
            env([&format!("OPENAI_{k}_API_KEY"), "OPENAI_API_KEY"])
        } else {
            None
        };
        let (base_url_env, env_url) = env_url.unzip();
        let (api_key_env, env_key) = env_key.unzip();
        OpenAiSite {
            base_url: stored_url.map(str::to_string).or(env_url),
            base_url_env,
            api_key: stored_key.or(env_key),
            api_key_env,
        }
    }

    /// The Groq endpoint: the one dictation uses, or Groq's.
    fn groq_base_url(&self) -> String {
        self.dictation
            .url
            .strip_suffix("/audio/transcriptions")
            .map_or_else(|| "https://api.groq.com/openai/v1".into(), str::to_string)
    }

    /// The site for `provider` with the stored fields, when it is the stored provider.
    fn site_for(&self, kind: Kind, provider: &str) -> SpeechSite {
        let provider = provider.to_string();
        let mut fields = self.stored_site(kind, &provider);
        let mut api_key = None;
        if provider == "openai" {
            let k = kind.openai_env();
            let stored_url = fields.get("baseUrl").and_then(Value::as_str);
            let endpoint = self.openai_endpoint(kind, self.stored_key(kind), stored_url);
            api_key = endpoint.api_key;
            if let Some(url) = endpoint.base_url {
                fields.insert("baseUrl".into(), url.into());
            }
            if let Some(v) = self.env(&format!("{k}_MODEL")) {
                fields.insert("model".into(), v.into());
            }
            match kind {
                Kind::Dictation | Kind::Stt => {
                    if let Some(v) = self
                        .env("STT_CONFIDENCE_THRESHOLD")
                        .and_then(|v| v.parse::<f64>().ok())
                        .filter(|v| v.is_finite())
                    {
                        fields.insert("confidenceThreshold".into(), json!(v));
                    }
                }
                Kind::Tts => {
                    if let Some(v) = self.env("TTS_VOICE") {
                        fields.insert("voice".into(), v.into());
                    }
                }
            }
        }
        if provider == "local" {
            if let Some(v) = self.env(kind.env_local_model()) {
                fields.insert("model".into(), v.into());
            }
            if kind == Kind::Tts {
                for (env, field) in [
                    ("PASEO_VOICE_LOCAL_TTS_SPEAKER_ID", "speakerId"),
                    ("PASEO_VOICE_LOCAL_TTS_SPEED", "speed"),
                ] {
                    if let Some(v) = self
                        .env(env)
                        .and_then(|v| v.parse::<f64>().ok())
                        .filter(|v| v.is_finite())
                    {
                        fields.insert(field.into(), json!(v));
                    }
                }
            }
        }
        if provider == "groq" {
            api_key = (self.groq_key)();
            if kind == Kind::Dictation {
                let (url, model) = self.dictation_groq_endpoint(&fields);
                fields.insert("model".into(), model.into());
                fields.insert("url".into(), url.into());
            } else if fields.get("baseUrl").and_then(Value::as_str).is_none() {
                fields.insert("baseUrl".into(), self.groq_base_url().into());
            }
        }
        fields.remove("apiKey");
        SpeechSite { fields, api_key }
    }

    /// Dictation's Groq transcription URL and model: a field set in config.toml `[dictation]`,
    /// else the stored site's (`baseUrl`, `model`), else config.toml's default.
    fn dictation_groq_endpoint(&self, stored: &Map<String, Value>) -> (String, String) {
        let text = |k: &str| {
            stored
                .get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|v| !v.is_empty())
        };
        let url = match text("baseUrl") {
            Some(base) if !self.dictation.url_set => {
                format!("{}/audio/transcriptions", base.trim_end_matches('/'))
            }
            _ => self.dictation.url.clone(),
        };
        let model = match text("model") {
            Some(m) if !self.dictation.model_set => m.to_string(),
            _ => self.dictation.model.clone(),
        };
        (url, model)
    }

    /// Dictation's Groq URL and model, for clips other hosts forward here.
    pub fn dictation_groq(&self) -> (String, String) {
        self.dictation_groq_endpoint(&self.stored_site(Kind::Dictation, "groq"))
    }

    /// The stored `language` of a site, whichever provider is in effect (as TS reads it).
    fn stored_language(&self, kind: Kind) -> Option<String> {
        obj(self.tree(kind.feature()).get(kind.key()))
            .get("language")
            .and_then(Value::as_str)
            .map(str::to_string)
    }

    /// Voice mode's language: its variables, its site, dictation's site, then English (TS
    /// `voiceLanguage`).
    pub fn language(&self) -> String {
        self.first_env(Kind::Stt.env_language())
            .map(|(_, v)| v.to_string())
            .or_else(|| self.stored_language(Kind::Stt))
            .or_else(|| self.stored_language(Kind::Dictation))
            .unwrap_or_else(|| DEFAULT_LANGUAGE.into())
    }

    /// Dictation's language, when one is set (TS `dictationLanguage`); else the engine detects it.
    pub fn dictation_language(&self) -> Option<String> {
        self.first_env(Kind::Dictation.env_language())
            .map(|(_, v)| v.to_string())
            .or_else(|| self.stored_language(Kind::Dictation))
    }

    /// How dictation transcribes with the settings now.
    pub fn dictation_route(&self) -> DictationRoute {
        if !self.dictation_enabled() {
            return DictationRoute::Off;
        }
        let language = self.dictation_language();
        let (provider, site) = self.site(Kind::Dictation);
        if provider == "groq" {
            let text = |k: &str| site.str(k).unwrap_or_default().to_string();
            return DictationRoute::Groq {
                url: text("url"),
                model: text("model"),
                key: site.api_key.clone(),
                language,
            };
        }
        let stt = self
            .engine(&provider)
            .and_then(|e| log_err(e.speech_to_text(&site), "dictation speech-to-text"));
        DictationRoute::Engine {
            provider,
            stt,
            language,
        }
    }

    /// The models dictation's engine needs and does not have.
    pub async fn dictation_missing_models(&self) -> Vec<String> {
        let required = self.required_for(&[Kind::Dictation]);
        Self::missing_models(&required).await
    }

    fn engine(&self, id: &str) -> Option<&Arc<dyn SpeechEngine>> {
        self.engines.iter().find(|e| e.id() == id)
    }

    fn turn_site(&self) -> SpeechSite {
        SpeechSite {
            fields: obj(self.voice_mode().get("turnDetection")),
            api_key: None,
        }
    }

    /// The models dictation and the voice mode parts need from their engines, while each is on
    /// (`computeRequiredLocalModelIds`).
    fn required_models(&self) -> Vec<(Arc<dyn SpeechModels>, String)> {
        self.required_for(&Kind::ALL)
    }

    fn required_for(&self, kinds: &[Kind]) -> Vec<(Arc<dyn SpeechModels>, String)> {
        let mut parts = Vec::new();
        if kinds.contains(&Kind::Stt) && self.voice_enabled() {
            parts.push((
                SpeechPart::TurnDetection,
                self.turn_provider(),
                self.turn_site(),
            ));
        }
        for &kind in kinds {
            if self.enabled(kind) {
                let (provider, site) = self.site(kind);
                parts.push((kind.part(), provider, site));
            }
        }
        let mut out: Vec<(Arc<dyn SpeechModels>, String)> = Vec::new();
        for (part, provider, site) in parts {
            let Some(engine) = self.engine(&provider) else {
                continue;
            };
            if let (Some(models), Some(id)) = (engine.models(), engine.model_for(part, &site))
                && !out.iter().any(|(_, have)| *have == id)
            {
                out.push((models, id));
            }
        }
        out
    }

    async fn missing_models(required: &[(Arc<dyn SpeechModels>, String)]) -> Vec<String> {
        let mut missing = Vec::new();
        for (models, id) in required {
            missing.extend(models.missing(std::slice::from_ref(id)).await);
        }
        missing
    }

    /// Download the missing models in the background, unless a download runs or the last one
    /// failed (`startBackgroundDownload`). A settings change clears the failure first.
    pub async fn fetch_missing_models(self: &Arc<Self>) {
        let required = self.required_models();
        let missing = Self::missing_models(&required).await;
        if missing.is_empty() {
            return;
        }
        {
            let mut d = paseo_core::lock(&self.download);
            if d.in_progress || d.error.is_some() {
                return;
            }
            d.in_progress = true;
        }
        tracing::info!(models = ?missing, "downloading missing local speech models");
        let me = self.clone();
        tokio::spawn(async move {
            let downloads = required
                .into_iter()
                .filter(|(_, id)| missing.contains(id))
                .map(|(models, id)| async move { models.download(&id).await });
            let result = futures::future::try_join_all(downloads).await;
            let mut d = paseo_core::lock(&me.download);
            d.in_progress = false;
            match result {
                Ok(_) => {
                    d.error = None;
                    tracing::info!("local speech models are ready");
                }
                Err(e) => {
                    tracing::warn!("local speech model download failed: {e:#}");
                    d.error = Some(format!("{e:#}"));
                }
            }
        });
    }

    /// The engines with downloadable models, and the model ids dictation and voice mode need now.
    pub fn model_sources(&self) -> (Vec<Arc<dyn SpeechModels>>, Vec<String>) {
        let sources = self.engines.iter().filter_map(|e| e.models()).collect();
        let in_use = self
            .required_models()
            .into_iter()
            .map(|(_, id)| id)
            .collect();
        (sources, in_use)
    }

    /// Every engine's id.
    pub fn engine_ids(&self) -> Vec<String> {
        self.engines.iter().map(|e| e.id().to_string()).collect()
    }

    /// The default engine for `kind`, built from its site, for when `current` is rate limited:
    /// only when it is another engine and has its models.
    async fn fallback_engine(
        &self,
        kind: Kind,
        current: &str,
    ) -> Option<(&Arc<dyn SpeechEngine>, SpeechSite)> {
        let provider = kind.default_provider();
        if provider == current {
            return None;
        }
        let engine = self.engine(provider)?;
        let site = self.site_for(kind, provider);
        if let (Some(models), Some(id)) = (engine.models(), engine.model_for(kind.part(), &site))
            && !models.missing(&[id]).await.is_empty()
        {
            return None;
        }
        Some((engine, site))
    }

    /// The local text-to-speech engine, for when `current` fails.
    pub async fn fallback_tts(&self, current: &str) -> Option<Arc<dyn TextToSpeech>> {
        let (engine, site) = self.fallback_engine(Kind::Tts, current).await?;
        log_err(engine.text_to_speech(&site), "fallback text-to-speech")
    }

    /// The default speech-to-text engine, for when `current` is rate limited.
    pub async fn fallback_stt(&self, current: &str) -> Option<Arc<dyn SpeechToText>> {
        let (engine, site) = self.fallback_engine(Kind::Stt, current).await?;
        log_err(engine.speech_to_text(&site), "fallback speech-to-text")
    }

    /// Build the voice engines from the settings now.
    pub fn services(&self) -> Services {
        let enabled = self.voice_enabled();
        if !enabled {
            return Services {
                enabled,
                language: self.language(),
                ..Services::default()
            };
        }
        let turn_site = self.turn_site();
        let turn = self
            .engine(&self.turn_provider())
            .and_then(|e| log_err(e.turn_detector(&turn_site), "turn detection"));
        let (p, site) = self.site(Kind::Stt);
        let stt = self
            .engine(&p)
            .and_then(|e| log_err(e.speech_to_text(&site), "speech-to-text"));
        let (p, site) = self.site(Kind::Tts);
        let tts = self
            .engine(&p)
            .and_then(|e| log_err(e.text_to_speech(&site), "text-to-speech"));
        Services {
            turn,
            stt,
            tts,
            language: self.language(),
            enabled,
        }
    }

    /// `realtimeVoice` readiness (`buildRealtimeVoiceReadiness`).
    pub fn voice_readiness(&self, s: &Services) -> State {
        if !s.enabled {
            return State::new(
                false,
                false,
                "disabled",
                "Voice mode is off. Turn it on in Settings > Voice.",
            );
        }
        if s.turn.is_none() {
            return State::new(
                true,
                false,
                "turn_detection_unavailable",
                "Realtime voice is unavailable: turn-detection service is not ready.",
            );
        }
        if s.stt.is_none() {
            return State::new(
                true,
                false,
                "stt_unavailable",
                "Realtime voice is unavailable: speech-to-text service is not ready.",
            );
        }
        if s.tts.is_none() {
            let (provider, site) = self.site(Kind::Tts);
            let gone = self
                .engine(&provider)
                .and_then(|e| e.text_to_speech_gone(&site));
            let why = gone.unwrap_or("text-to-speech service is not ready.");
            return State::new(
                true,
                false,
                "tts_unavailable",
                &format!("Realtime voice is unavailable: {why}"),
            );
        }
        State::new(true, true, "ready", "Realtime voice is ready.")
    }

    /// The `SpeechReadinessSnapshot` (`buildDictationReadiness`). `dictation_available` is the
    /// `dictation` capability: this host's engine can transcribe, or a cluster host can for Groq.
    pub async fn readiness(&self, dictation_available: bool) -> Readiness {
        let services = self.services();
        let voice = self.voice_readiness(&services);
        let required = self.required_models();
        let missing = Self::missing_models(&required).await;
        let download = paseo_core::lock(&self.download).clone();
        let dictation = if !self.dictation_enabled() {
            State::new(false, false, "disabled", DICTATION_OFF)
        } else if dictation_available {
            State::new(true, true, "ready", "Dictation is ready.")
        } else {
            State::new(
                true,
                false,
                "stt_unavailable",
                "Dictation is unavailable: speech-to-text service is not ready.",
            )
        };
        let feature = feature_state(&voice, &dictation, &missing, &download);
        Readiness {
            services,
            voice,
            dictation,
            feature,
            required: required.into_iter().map(|(_, id)| id).collect(),
            missing,
            download,
        }
    }

    /// `{features, envOverrides}` as `get_daemon_config` carries them (`readSpeechSettings`).
    pub fn read(&self) -> Value {
        let mut overrides = BTreeMap::new();
        let mut record = |path: String, names: &[&str]| {
            if let Some((name, _)) = self.first_env(names) {
                overrides.insert(path, name.to_string());
            }
        };
        record(
            "features.dictation.enabled".into(),
            &["PASEO_DICTATION_ENABLED"],
        );
        record(
            "features.voiceMode.enabled".into(),
            &["PASEO_VOICE_MODE_ENABLED"],
        );
        record(
            "features.voiceMode.turnDetection.provider".into(),
            &["PASEO_VOICE_TURN_DETECTION_PROVIDER"],
        );
        let vm = self.voice_mode();
        let mut voice_mode = Map::new();
        voice_mode.insert("enabled".into(), self.voice_enabled().into());
        if let Some(llm) = vm.get("llm") {
            voice_mode.insert("llm".into(), llm.clone());
        }
        if let Some(Value::Object(td)) = vm.get("turnDetection") {
            let mut td = td.clone();
            td.insert("provider".into(), self.turn_provider().into());
            voice_mode.insert("turnDetection".into(), Value::Object(td));
        }
        let mut dictation = Map::new();
        dictation.insert("enabled".into(), self.dictation_enabled().into());
        let mut from_config = Vec::new();
        let mut from_env = Vec::new();
        for kind in Kind::ALL {
            let provider = self.provider(kind);
            let path = kind.path();
            record(format!("{path}.provider"), &[kind.env_provider()]);
            let mut site = self.stored_site(kind, &provider);
            site.remove("apiKey");
            let model_env = match provider.as_str() {
                "openai" => Some(format!("{}_MODEL", kind.openai_env())),
                "local" => Some(kind.env_local_model().to_string()),
                _ => None,
            };
            if let Some(env) = model_env {
                record(format!("{path}.model"), &[&env]);
            }
            if kind.is_stt() {
                record(format!("{path}.language"), kind.env_language());
            }
            if provider == "openai" {
                let key = self.stored_key(kind);
                let has_key = key.is_some();
                let url = site.get("baseUrl").and_then(Value::as_str);
                let endpoint = self.openai_endpoint(kind, key, url);
                for (field, name) in [
                    ("apiKey", endpoint.api_key_env),
                    ("baseUrl", endpoint.base_url_env),
                ] {
                    if let Some(name) = name {
                        from_env.push((format!("{path}.{field}"), name));
                    }
                }
                let custom = !openai_endpoint::is_official(endpoint.base_url.as_deref());
                site.insert("hasCustomBaseUrl".into(), custom.into());
                if kind.is_stt() {
                    record(
                        format!("{path}.confidenceThreshold"),
                        &["STT_CONFIDENCE_THRESHOLD"],
                    );
                } else {
                    record(format!("{path}.voice"), &["TTS_VOICE"]);
                }
                site.insert("hasApiKey".into(), has_key.into());
            } else if provider == "groq" {
                site.insert("hasApiKey".into(), (self.groq_key)().is_some().into());
            } else if provider == "local" && kind == Kind::Tts {
                record(
                    format!("{path}.speakerId"),
                    &["PASEO_VOICE_LOCAL_TTS_SPEAKER_ID"],
                );
                record(format!("{path}.speed"), &["PASEO_VOICE_LOCAL_TTS_SPEED"]);
            }
            if kind == Kind::Dictation && provider == "groq" {
                // config.toml `[dictation]` fields win over the stored site.
                let (url, model) = self.dictation_groq_endpoint(&site);
                for (set, field, value) in [
                    (
                        self.dictation.url_set,
                        "baseUrl",
                        url.trim_end_matches("/audio/transcriptions").to_string(),
                    ),
                    (self.dictation.model_set, "model", model),
                ] {
                    if set {
                        from_config.push(format!("{path}.{field}"));
                        site.insert(field.into(), value.into());
                    }
                }
            }
            site.insert("provider".into(), provider.into());
            let tree = if kind == Kind::Dictation {
                &mut dictation
            } else {
                &mut voice_mode
            };
            tree.insert(kind.key().into(), Value::Object(site));
        }
        overrides.extend(from_env);
        for path in from_config {
            overrides.insert(path, DICTATION_SOURCE.into());
        }
        json!({
            "features": {"dictation": dictation, "voiceMode": voice_mode},
            "envOverrides": overrides,
        })
    }

    /// Apply a `SpeechSettingsPatch` (`mergeSpeechSettingsPatch`).
    pub async fn patch(&self, patch: &Value) -> ApiResult<()> {
        let patch = patch
            .as_object()
            .ok_or_else(|| ApiError::bad_request("speech settings patch must be an object"))?;
        let mut trees = Vec::new();
        let mut key_changes: Vec<(Kind, Option<String>)> = Vec::new();
        for feature in ["dictation", "voiceMode"] {
            let Some(p) = patch.get(feature).filter(|v| !v.is_null()) else {
                continue;
            };
            let p = p
                .as_object()
                .ok_or_else(|| ApiError::bad_request(format!("{feature} must be an object")))?;
            let tree = self.patch_tree(feature, p, &mut key_changes)?;
            trees.push((feature, tree));
        }
        if trees.is_empty() {
            return Ok(());
        }
        for (kind, key) in &key_changes {
            match key {
                Some(k) => self.secrets.set(kind.secret(), k).await,
                None => self.secrets.delete(kind.secret()).await,
            }
            .map_err(internal)?;
        }
        let next = {
            let mut stored = paseo_core::lock(&self.stored);
            let mut next = stored.as_object().cloned().unwrap_or_default();
            for (feature, tree) in trees {
                next.insert(feature.into(), Value::Object(tree));
            }
            *stored = Value::Object(next);
            stored.clone()
        };
        {
            let mut keys = paseo_core::lock(&self.keys);
            for (kind, key) in key_changes {
                match key {
                    Some(k) => keys.insert(kind.secret(), k),
                    None => keys.remove(kind.secret()),
                };
            }
        }
        self.db
            .kv_set(SETTINGS_KEY, next.to_string())
            .await
            .map_err(internal)?;
        // A failure for the previous selection must not block downloading the new one.
        paseo_core::lock(&self.download).error = None;
        Ok(())
    }

    /// One feature tree (`dictation` or `voiceMode`) with `patch` merged in.
    fn patch_tree(
        &self,
        feature: &str,
        patch: &Map<String, Value>,
        key_changes: &mut Vec<(Kind, Option<String>)>,
    ) -> ApiResult<Map<String, Value>> {
        let mut tree = self.tree(feature);
        let kind_of = |field: &str| {
            Kind::ALL
                .into_iter()
                .find(|k| k.feature() == feature && k.key() == field)
        };
        for (field, value) in patch {
            if let Some(kind) = kind_of(field) {
                let p = value
                    .as_object()
                    .ok_or_else(|| ApiError::bad_request(format!("{field} must be an object")))?;
                let current = obj(tree.get(field.as_str()));
                let (site, mut key) = merge_site(current.clone(), p, kind)?;
                if key.is_none() && self.changes_server(kind, &current, &site) {
                    // The saved key is for the server it was saved with.
                    key = Some(None);
                }
                if site.get("provider").and_then(Value::as_str) == Some("groq")
                    && p.get("apiKey").is_some_and(|k| !k.is_null())
                {
                    return Err(ApiError::bad_request(GROQ_KEY_ERROR));
                }
                self.check_model(kind, &site)?;
                if let Some(k) = key {
                    key_changes.push((kind, k));
                }
                tree.insert(field.clone(), Value::Object(site));
                continue;
            }
            match field.as_str() {
                "llm" | "turnDetection" if feature == "voiceMode" => {
                    let p = value.as_object().ok_or_else(|| {
                        ApiError::bad_request(format!("{field} must be an object"))
                    })?;
                    let merged = merge_fields(obj(tree.get(field.as_str())), p);
                    tree.insert(field.clone(), Value::Object(merged));
                }
                "enabled" => match value {
                    Value::Null => {
                        tree.remove("enabled");
                    }
                    Value::Bool(b) => {
                        tree.insert("enabled".into(), (*b).into());
                    }
                    _ => {
                        return Err(ApiError::bad_request(format!(
                            "{feature}.enabled must be a boolean"
                        )));
                    }
                },
                other => {
                    tree =
                        merge_fields(tree, &Map::from_iter([(other.to_string(), value.clone())]));
                }
            }
        }
        check_tree(feature, &mut tree)
            .map_err(|e| ApiError::bad_request(format!("Invalid speech settings: {e}")))?;
        Ok(tree)
    }

    /// Whether an `openai` site now reaches another server (`clearApiKeyOnHostChange`).
    fn changes_server(
        &self,
        kind: Kind,
        before: &Map<String, Value>,
        after: &Map<String, Value>,
    ) -> bool {
        let provider = after.get("provider").and_then(Value::as_str);
        let url = |site: &Map<String, Value>| {
            let stored = site.get("baseUrl").and_then(Value::as_str);
            self.openai_endpoint(kind, None, stored).base_url
        };
        provider == Some("openai")
            && before.get("baseUrl") != after.get("baseUrl")
            && !openai_endpoint::same_origin(url(before).as_deref(), url(after).as_deref())
    }

    /// A site's `model` must be one its engine runs, when the engine runs downloaded models.
    fn check_model(&self, kind: Kind, site: &Map<String, Value>) -> ApiResult<()> {
        let provider = site
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or(kind.default_provider());
        let Some(model) = site.get("model").and_then(Value::as_str) else {
            return Ok(());
        };
        let Some(models) = self.engine(provider).and_then(|e| e.models()) else {
            return Ok(());
        };
        if models.knows(kind.part(), model) {
            return Ok(());
        }
        let what = if kind.is_stt() {
            "speech-to-text"
        } else {
            "voice"
        };
        Err(ApiError::bad_request(format!(
            "Unknown local {what} model: {model}"
        )))
    }
}

fn log_err<T>(r: anyhow::Result<Option<T>>, what: &str) -> Option<T> {
    r.unwrap_or_else(|e| {
        tracing::warn!("speech {what} engine failed to start: {e:#}");
        None
    })
}

/// `mergeFields`: `null` or a blank string deletes, strings are trimmed, absent keys stay.
fn merge_fields(mut current: Map<String, Value>, patch: &Map<String, Value>) -> Map<String, Value> {
    for (k, v) in patch {
        match v {
            Value::Null => {
                current.remove(k);
            }
            Value::String(s) if s.trim().is_empty() => {
                current.remove(k);
            }
            Value::String(s) => {
                current.insert(k.clone(), s.trim().into());
            }
            other => {
                current.insert(k.clone(), other.clone());
            }
        }
    }
    current
}

/// A field's type in the strict `PersistedConfigSchema` feature schemas.
#[derive(Clone, Copy)]
enum Field {
    /// `z.string().min(1)`.
    Text,
    /// `z.string()`.
    AnyText,
    /// `z.number()`.
    Number,
    /// `z.number().int()`.
    Integer,
    Bool,
}

fn check_field(path: &str, value: &Value, field: Field) -> Result<(), String> {
    let ok = match field {
        Field::Text => value.as_str().is_some_and(|s| !s.is_empty()),
        Field::AnyText => value.is_string(),
        Field::Number => value.is_number(),
        Field::Integer => value.as_f64().is_some_and(|n| n.fract() == 0.0),
        Field::Bool => value.is_boolean(),
    };
    if ok {
        return Ok(());
    }
    Err(match field {
        Field::Text | Field::AnyText => format!("{path} must be a string"),
        Field::Number => format!("{path} must be a number"),
        Field::Integer => format!("{path} must be an integer"),
        Field::Bool => format!("{path} must be a boolean"),
    })
}

/// A `.strict()` object: only `fields`, each of its type.
fn check_object(path: &str, value: &Value, fields: &[(&str, Field)]) -> Result<(), String> {
    let object = value
        .as_object()
        .ok_or_else(|| format!("{path} must be an object"))?;
    for (key, v) in object {
        let (_, field) = fields
            .iter()
            .find(|(name, _)| name == key)
            .ok_or_else(|| format!("unrecognized key {path}.{key}"))?;
        check_field(&format!("{path}.{key}"), v, *field)?;
    }
    Ok(())
}

/// `SpeechSttConfigSchema` / `SpeechTtsConfigSchema`, with this fork's `groq` engine.
fn check_site(path: &str, value: &Value, stt: bool) -> Result<(), String> {
    use Field::*;
    let provider = value.get("provider").and_then(Value::as_str);
    let fields: &[(&str, Field)] = match (stt, provider) {
        (true, Some("local")) => &[("provider", Text), ("model", Text), ("language", Text)],
        (true, Some("openai")) => &[
            ("provider", Text),
            ("baseUrl", Text),
            ("model", Text),
            ("language", Text),
            ("confidenceThreshold", Number),
        ],
        (true, Some("groq")) => &[
            ("provider", Text),
            ("baseUrl", Text),
            ("model", Text),
            ("language", Text),
        ],
        (false, Some("local")) => &[
            ("provider", Text),
            ("model", Text),
            ("speakerId", Integer),
            ("speed", Number),
        ],
        (false, Some("openai" | "groq")) => &[
            ("provider", Text),
            ("baseUrl", Text),
            ("model", Text),
            ("voice", Text),
        ],
        (_, Some(other)) => return Err(format!("{path}.provider: unknown provider '{other}'")),
        (_, None) => return Err(format!("{path}.provider is required")),
    };
    check_object(path, value, fields)
}

/// `FeatureDictationSchema` / `FeatureVoiceModeSchema` for a merged tree. Normalizes the turn
/// detection provider as `SpeechProviderIdSchema` does.
fn check_tree(feature: &str, tree: &mut Map<String, Value>) -> Result<(), String> {
    use Field::*;
    let path = format!("features.{feature}");
    if let Some(Value::Object(td)) = tree.get_mut("turnDetection")
        && let Some(Value::String(p)) = td.get_mut("provider")
    {
        *p = p.trim().to_ascii_lowercase();
    }
    for (key, value) in tree.iter() {
        let at = format!("{path}.{key}");
        match (feature, key.as_str()) {
            (_, "enabled") => check_field(&at, value, Bool)?,
            (_, "stt") => check_site(&at, value, true)?,
            ("voiceMode", "tts") => check_site(&at, value, false)?,
            ("voiceMode", "llm") => {
                check_object(&at, value, &[("provider", AnyText), ("model", Text)])?
            }
            ("voiceMode", "turnDetection") => {
                check_object(&at, value, &[("provider", Text)])?;
                if let Some(p) = value.get("provider").and_then(Value::as_str)
                    && !matches!(p, "local" | "openai")
                {
                    return Err(format!("{at}.provider: unknown provider '{p}'"));
                }
            }
            _ => return Err(format!("unrecognized key {at}")),
        }
    }
    Ok(())
}

/// `mergeSite`: a new provider starts the site over. The API key goes to the secret store, never
/// into the tree: the second value is `Some(Some(key))` to store, `Some(None)` to delete.
type KeyChange = Option<Option<String>>;

fn merge_site(
    current: Map<String, Value>,
    patch: &Map<String, Value>,
    kind: Kind,
) -> ApiResult<(Map<String, Value>, KeyChange)> {
    let current_provider = current
        .get("provider")
        .and_then(Value::as_str)
        .unwrap_or(kind.default_provider())
        .to_string();
    let provider_changed = match patch.get("provider") {
        Some(Value::String(p)) => p.trim() != current_provider,
        Some(Value::Null) => true,
        _ => false,
    };
    let mut fields = patch.clone();
    let key = match fields.remove("apiKey") {
        Some(Value::String(k)) if !k.trim().is_empty() => Some(Some(k.trim().to_string())),
        Some(Value::String(_) | Value::Null) => Some(None),
        Some(_) => return Err(ApiError::bad_request("apiKey must be a string")),
        None => provider_changed.then_some(None),
    };
    let base = if provider_changed {
        Map::new()
    } else {
        current
    };
    let mut next = merge_fields(base, &fields);
    if !next.contains_key("provider") {
        next.insert("provider".into(), kind.default_provider().into());
    }
    Ok((next, key))
}

/// An `openai` site's server and key, with the variable each came from.
struct OpenAiSite {
    base_url: Option<String>,
    base_url_env: Option<String>,
    api_key: Option<String>,
    api_key_env: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TS `resolveOpenAiEndpoint` and `clearApiKeyOnHostChange`.
    #[tokio::test]
    async fn openai_keys_stay_with_their_server() -> anyhow::Result<()> {
        let s = settings(&[("OPENAI_API_KEY", "sk-host")], false).await?;
        let patch = |stt: Value| json!({"dictation": {"stt": stt}});
        let key = || s.site(Kind::Dictation).1.api_key;
        let read = || s.read()["features"]["dictation"]["stt"].clone();
        let from_env = || s.read()["envOverrides"]["features.dictation.stt.apiKey"].clone();
        s.patch(&patch(json!({"provider": "openai"}))).await?;
        assert_eq!(key().as_deref(), Some("sk-host"));
        assert_eq!(from_env(), "OPENAI_API_KEY");
        assert_eq!(read()["hasCustomBaseUrl"], false);

        // A saved custom server never gets the host's OpenAI key.
        s.patch(&patch(json!({"baseUrl": "http://a.test/v1"})))
            .await?;
        assert_eq!(key(), None);
        assert_eq!(from_env(), Value::Null);
        assert_eq!(read()["hasCustomBaseUrl"], true);

        // Its own key survives another path, and is dropped with another server.
        s.patch(&patch(json!({"apiKey": "sk-a"}))).await?;
        s.patch(&patch(json!({"baseUrl": "http://a.test/v2"})))
            .await?;
        assert_eq!(key().as_deref(), Some("sk-a"));
        s.patch(&patch(json!({"baseUrl": "http://b.test/v1"})))
            .await?;
        assert_eq!(key(), None);
        assert_eq!(read()["hasApiKey"], false);
        // Unless the same change brings a key.
        s.patch(&patch(json!({"baseUrl": null, "apiKey": "sk-b"})))
            .await?;
        assert_eq!(key().as_deref(), Some("sk-b"));

        // A server set in the environment is the host's own choice, so it gets the host's key.
        let env = [
            ("OPENAI_API_KEY", "k"),
            ("OPENAI_BASE_URL", "http://c.test"),
        ];
        let s = settings(&env, false).await?;
        s.patch(&patch(json!({"provider": "openai"}))).await?;
        let (_, site) = s.site(Kind::Dictation);
        assert_eq!(site.api_key.as_deref(), Some("k"));
        assert_eq!(site.str("baseUrl"), Some("http://c.test"));
        Ok(())
    }

    async fn settings(env: &[(&str, &str)], url_set: bool) -> anyhow::Result<Settings> {
        let db = paseo_core::db::Db::open_in_memory()?;
        let secrets: Arc<dyn SecretStore> =
            Arc::new(paseo_core::secrets::SqliteSecrets::new(db.clone()));
        Settings::load(
            db,
            secrets,
            Vec::new(),
            env.iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
            DictationInfo {
                model: "whisper-large-v3-turbo".into(),
                url: "https://groq.test/openai/v1/audio/transcriptions".into(),
                model_set: false,
                url_set,
            },
            Arc::new(|| Some("gsk".into())),
        )
        .await
    }

    #[tokio::test]
    async fn dictation_defaults_to_groq_on_the_host_key() -> anyhow::Result<()> {
        let s = settings(&[], false).await?;
        let r = s.read();
        assert_eq!(
            r["features"]["dictation"],
            json!({"enabled": true, "stt": {"provider": "groq", "hasApiKey": true}})
        );
        assert_eq!(r["envOverrides"], json!({}));
        let DictationRoute::Groq {
            url,
            model,
            key,
            language,
        } = s.dictation_route()
        else {
            anyhow::bail!("dictation is not on Groq");
        };
        assert_eq!(url, "https://groq.test/openai/v1/audio/transcriptions");
        assert_eq!(model, "whisper-large-v3-turbo");
        assert_eq!(key.as_deref(), Some("gsk"));
        assert_eq!(language, None);

        // A stored Groq site picks its own endpoint, unless config.toml sets it.
        s.patch(&json!({"dictation": {"stt": {"baseUrl": "https://other/v1", "model": "m"}}}))
            .await?;
        let DictationRoute::Groq { url, model, .. } = s.dictation_route() else {
            anyhow::bail!("dictation is not on Groq");
        };
        assert_eq!(
            (url.as_str(), model.as_str()),
            ("https://other/v1/audio/transcriptions", "m")
        );
        let pinned = settings(&[], true).await?;
        assert_eq!(
            pinned.read()["envOverrides"],
            json!({"features.dictation.stt.baseUrl": "config.toml [dictation]"})
        );
        Ok(())
    }

    #[tokio::test]
    async fn dictation_environment_wins_like_ts() -> anyhow::Result<()> {
        let s = settings(
            &[
                ("PASEO_DICTATION_ENABLED", "off"),
                ("PASEO_DICTATION_STT_PROVIDER", "local"),
                ("PASEO_DICTATION_LOCAL_STT_MODEL", "whisper-tiny-en"),
                ("PASEO_DICTATION_LANGUAGE", "fr"),
            ],
            false,
        )
        .await?;
        s.patch(&json!({"dictation": {"enabled": true, "stt": {"provider": "openai"}}}))
            .await?;
        let r = s.read();
        assert_eq!(r["features"]["dictation"]["enabled"], false);
        assert_eq!(r["features"]["dictation"]["stt"]["provider"], "local");
        assert_eq!(
            r["envOverrides"],
            json!({
                "features.dictation.enabled": "PASEO_DICTATION_ENABLED",
                "features.dictation.stt.provider": "PASEO_DICTATION_STT_PROVIDER",
                "features.dictation.stt.model": "PASEO_DICTATION_LOCAL_STT_MODEL",
                "features.dictation.stt.language": "PASEO_DICTATION_LANGUAGE",
                "features.voiceMode.stt.language": "PASEO_DICTATION_LANGUAGE",
            })
        );
        assert!(matches!(s.dictation_route(), DictationRoute::Off));
        assert_eq!(s.dictation_language().as_deref(), Some("fr"));
        assert_eq!(s.language(), "fr");
        Ok(())
    }

    /// TS `resolveOptionalBooleanFlag`: a set variable it cannot read gives the default, not the
    /// stored value.
    #[tokio::test]
    async fn an_unreadable_flag_gives_the_default() -> anyhow::Result<()> {
        let s = settings(
            &[
                ("PASEO_VOICE_MODE_ENABLED", "maybe"),
                ("PASEO_DICTATION_ENABLED", "maybe"),
            ],
            false,
        )
        .await?;
        s.patch(&json!({"voiceMode": {"enabled": true}, "dictation": {"enabled": false}}))
            .await?;
        assert!(!s.voice_enabled());
        assert!(s.dictation_enabled());
        Ok(())
    }

    /// TS reads a site's stored language whichever provider is in effect.
    #[tokio::test]
    async fn the_stored_language_holds_under_another_provider() -> anyhow::Result<()> {
        let s = settings(&[("PASEO_VOICE_STT_PROVIDER", "openai")], false).await?;
        s.patch(&json!({"voiceMode": {"stt": {"provider": "local", "language": "fr"}}}))
            .await?;
        assert_eq!(s.language(), "fr");
        Ok(())
    }

    #[tokio::test]
    async fn dictation_keys_and_language_stay_its_own() -> anyhow::Result<()> {
        let s = settings(&[], false).await?;
        s.patch(&json!({"dictation": {"stt": {"provider": "openai", "apiKey": "sk-d", "language": "de"}}}))
            .await?;
        let r = s.read();
        assert_eq!(r["features"]["dictation"]["stt"]["hasApiKey"], true);
        assert_eq!(r["features"]["voiceMode"]["stt"]["provider"], "local");
        assert_eq!(s.site(Kind::Dictation).1.api_key.as_deref(), Some("sk-d"));
        assert_eq!(s.site(Kind::Stt).1.api_key, None);
        // Voice mode's language falls back to dictation's (TS `voiceLanguage`).
        assert_eq!(s.language(), "de");
        // Groq sites use the host's key.
        let e = s
            .patch(&json!({"dictation": {"stt": {"provider": "groq", "apiKey": "gsk-site"}}}))
            .await
            .err()
            .map(|e| e.code);
        assert_eq!(e.as_deref(), Some("bad_request"));
        Ok(())
    }

    /// TS parses each patched tree with the strict `PersistedConfigSchema` feature schemas.
    #[tokio::test]
    async fn a_patch_ts_rejects_is_a_bad_request() -> anyhow::Result<()> {
        let s = settings(&[], false).await?;
        let before = s.read();
        for patch in [
            json!({"voiceMode": {"stt": {"provider": "whisper"}}}),
            json!({"voiceMode": {"stt": {"provider": "local", "voice": "nova"}}}),
            json!({"voiceMode": {"stt": {"provider": "local", "language": 7}}}),
            json!({"voiceMode": {"stt": {"provider": "openai", "confidenceThreshold": "high"}}}),
            json!({"voiceMode": {"tts": {"provider": "local", "speed": "fast"}}}),
            json!({"voiceMode": {"tts": {"provider": "local", "speakerId": 1.5}}}),
            json!({"voiceMode": {"tts": {"provider": "openai", "language": "de"}}}),
            json!({"voiceMode": {"turnDetection": {"provider": "groq"}}}),
            json!({"voiceMode": {"turnDetection": {"mode": "fast"}}}),
            json!({"voiceMode": {"llm": {"provider": 3}}}),
            json!({"voiceMode": {"llm": {"temperature": 1}}}),
            json!({"voiceMode": {"wakeWord": "paseo"}}),
            json!({"dictation": {"tts": {"provider": "local"}}}),
            json!({"dictation": {"stt": {"provider": "local", "model": 5}}}),
            json!({"voiceMode": {"enabled": true, "stt": {"provider": "local", "speed": 1}}}),
        ] {
            let e = s.patch(&patch).await.err().map(|e| e.code);
            assert_eq!(e.as_deref(), Some("bad_request"), "{patch}");
        }
        assert_eq!(s.read(), before);

        s.patch(&json!({"voiceMode": {
            "turnDetection": {"provider": " OpenAI "},
            "llm": {"provider": "claude", "model": "m"},
            "stt": {"provider": "openai", "confidenceThreshold": -1.5, "language": "de"},
            "tts": {"provider": "local", "speakerId": 2, "speed": 1.2},
        }}))
        .await?;
        let vm = s.read()["features"]["voiceMode"].clone();
        assert_eq!(vm["turnDetection"], json!({"provider": "openai"}));
        assert_eq!(vm["llm"], json!({"provider": "claude", "model": "m"}));
        assert_eq!(vm["tts"]["speakerId"], 2);
        // Clearing a field TS would reject is a delete, as in TS.
        s.patch(&json!({"voiceMode": {"wakeWord": null, "llm": {"model": ""}}}))
            .await?;
        Ok(())
    }

    #[test]
    fn merge_fields_deletes_on_null_and_blank() {
        let cur = Map::from_iter([("a".to_string(), json!("x")), ("b".to_string(), json!("y"))]);
        let patch = Map::from_iter([
            ("a".to_string(), Value::Null),
            ("b".to_string(), json!("  ")),
            ("c".to_string(), json!(" z ")),
        ]);
        assert_eq!(Value::Object(merge_fields(cur, &patch)), json!({"c": "z"}));
    }

    #[test]
    fn a_new_provider_starts_the_site_over_and_drops_the_key() -> ApiResult<()> {
        let cur = Map::from_iter([
            ("provider".to_string(), json!("openai")),
            ("model".to_string(), json!("whisper-1")),
        ]);
        let patch = Map::from_iter([("provider".to_string(), json!("local"))]);
        let (site, key) = merge_site(cur.clone(), &patch, Kind::Stt)?;
        assert_eq!(Value::Object(site), json!({"provider": "local"}));
        assert_eq!(key, Some(None));

        let patch = Map::from_iter([("apiKey".to_string(), json!("sk-1"))]);
        let (site, key) = merge_site(cur, &patch, Kind::Stt)?;
        assert_eq!(
            Value::Object(site),
            json!({"provider": "openai", "model": "whisper-1"})
        );
        assert_eq!(key, Some(Some("sk-1".into())));
        Ok(())
    }
}
