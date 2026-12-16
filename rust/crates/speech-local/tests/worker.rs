//! The speech worker with real models: Piper speaks a sentence, Silero finds the turn in it, and
//! Whisper transcribes it back. The models download from the sherpa-onnx releases (about 140 MB),
//! so this runs only when `PASEO_TEST_SPEECH_MODELS` names a directory to keep them in.
//!
//! The download failure paths and the worker protocol run without models.

use std::path::PathBuf;

use paseo_speech_local::protocol::VadEvent;
use paseo_speech_local::{InstallState, LocalSpeech, ModelLibrary, WorkerCommand, catalog};

fn worker() -> WorkerCommand {
    WorkerCommand {
        program: PathBuf::from(env!("CARGO_BIN_EXE_paseo-speech-worker")),
        installed: None,
        args: Vec::new(),
    }
}

fn resample(samples: &[i16], from: u32, to: u32) -> Vec<i16> {
    let out = (samples.len() as u64 * u64::from(to) / u64::from(from)) as usize;
    let step = f64::from(from) / f64::from(to);
    (0..out)
        .map(|i| {
            let pos = i as f64 * step;
            let idx = (pos as usize).min(samples.len() - 1);
            let next = (idx + 1).min(samples.len() - 1);
            let frac = pos - pos.floor();
            (f64::from(samples[idx]) + (f64::from(samples[next]) - f64::from(samples[idx])) * frac)
                .round() as i16
        })
        .collect()
}

#[tokio::test]
async fn a_spoken_sentence_round_trips() -> anyhow::Result<()> {
    let Some(dir) = std::env::var_os("PASEO_TEST_SPEECH_MODELS") else {
        eprintln!("PASEO_TEST_SPEECH_MODELS is not set; skipping");
        return Ok(());
    };
    let library = ModelLibrary::new(PathBuf::from(dir), reqwest::Client::new());
    let (tts, stt) = ("piper-en-us-libritts-r", "whisper-tiny-en");
    let (a, b) = tokio::join!(library.download(tts), library.download(stt));
    a?;
    b?;
    let spec = catalog::get(tts).ok_or_else(|| anyhow::anyhow!("spec"))?;
    assert_eq!(library.state(spec).await, InstallState::Installed);

    let speech = LocalSpeech::new(library, worker());
    let (pcm, rate) = speech
        .synthesize(tts, "Hello world, this is a test of voice mode.", 0, 1.0)
        .await?;
    assert!(rate > 0);
    let samples: Vec<i16> = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect();
    assert!(samples.len() > rate as usize, "at least a second of speech");
    let speech16 = resample(&samples, rate, 16_000);

    // Silence, the sentence, silence: one turn.
    let vad = speech.vad_session().await?;
    let mut audio = vec![0i16; 8_000];
    audio.extend_from_slice(&speech16);
    audio.extend(std::iter::repeat_n(0i16, 32_000));
    let mut events = Vec::new();
    for chunk in audio.chunks(1_600) {
        events.extend(vad.push(chunk).await?);
    }
    assert_eq!(
        events,
        vec![VadEvent::SpeechStarted, VadEvent::SpeechStopped]
    );

    let heard = speech.transcribe(stt, &speech16).await?;
    let text = heard.text.to_lowercase();
    assert!(
        text.contains("hello") && text.contains("test"),
        "heard {text:?}"
    );

    // Silence transcribes to nothing without loading anything.
    let quiet = speech.transcribe(stt, &[0i16; 16_000]).await?;
    assert_eq!(quiet.text, "");
    Ok(())
}

#[tokio::test]
async fn turn_detection_survives_moving_the_candidate_before_first_use() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let staged = dir.path().join("candidate");
    let installed = dir.path().join("installed");
    std::fs::copy(worker().program, &staged)?;
    let library = ModelLibrary::new(dir.path().to_owned(), reqwest::Client::new());
    let speech = LocalSpeech::new(
        library,
        WorkerCommand {
            program: staged.clone(),
            installed: Some(installed.clone()),
            args: Vec::new(),
        },
    );
    std::fs::rename(staged, installed)?;
    let vad = speech.vad_session().await?;
    assert!(vad.push(&[0i16; 16_000]).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn a_missing_model_fails_the_request_not_the_worker() -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let library = ModelLibrary::new(dir.path().to_path_buf(), reqwest::Client::new());
    let speech = LocalSpeech::new(library, worker());
    let err = speech
        .transcribe("whisper-tiny-en", &[1000i16; 16_000])
        .await
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(err.contains("model file is missing"), "{err}");
    // The worker is still up: voice activity runs from the bundled Silero model.
    let vad = speech.vad_session().await?;
    assert!(vad.push(&[0i16; 16_000]).await?.is_empty());
    Ok(())
}

#[tokio::test]
async fn a_download_that_is_not_the_archive_fails_and_is_reported() -> anyhow::Result<()> {
    let app = axum::Router::new().fallback(|| async { "not a model" });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move { axum::serve(listener, app).await });
    let dir = tempfile::tempdir()?;
    let library = ModelLibrary::with_base_url(
        dir.path().to_path_buf(),
        reqwest::Client::new(),
        format!("http://{addr}"),
    );
    let id = "piper-de-thorsten";
    let err = library.download(id).await.err().map(|e| e.to_string());
    assert!(
        err.as_deref()
            .is_some_and(|e| e.starts_with("Model archive size mismatch")),
        "{err:?}"
    );
    let spec = catalog::get(id).ok_or_else(|| anyhow::anyhow!("spec"))?;
    assert!(matches!(
        library.state(spec).await,
        InstallState::Failed { .. }
    ));
    assert!(!library.downloading(id));
    // Nothing partial is left behind.
    assert!(
        !dir.path()
            .join(".downloads")
            .join(spec.archive_name())
            .exists()
    );
    Ok(())
}
