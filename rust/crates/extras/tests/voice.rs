//! Voice mode end to end over a WebSocket: the built-in `openai` engine against a mock OpenAI
//! audio API, a stand-in `local` turn detector on synthesized audio, a fake agent, the `speak`
//! tool and barge-in; and the built-in `local` engine's model readiness and downloads.

#[path = "support/energy_vad.rs"]
mod energy_vad;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::http::{HeaderMap, Uri};
use base64::Engine;
use paseo_core::Permission;
use paseo_core::client::{CallEvent, Client};
use paseo_core::config::Config;
use paseo_core::db::Db;
use paseo_core::{ApiError, Caller, Ctx, MethodOpts};
use paseo_plugin::SpeechEngine;
use serde_json::{Value, json};
use tokio::sync::mpsc;

const TTS_BYTES: &[u8] = b"\x01\x00\x02\x00PCM";
const RATE: u32 = 16_000;
const AGENT: &str = "agt_voice";

#[derive(Clone, Debug)]
struct Hit {
    path: String,
    headers: HeaderMap,
    body: Bytes,
}

type Hits = Arc<Mutex<Vec<Hit>>>;

async fn mock() -> anyhow::Result<(String, Hits)> {
    let hits: Hits = Arc::default();
    let h = hits.clone();
    let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: Bytes| {
        let h = h.clone();
        async move {
            let path = uri.path().to_string();
            paseo_core::lock(&h).push(Hit {
                path: path.clone(),
                headers,
                body: body.clone(),
            });
            if path.ends_with("/audio/transcriptions") {
                json!({"text": " hello world "}).to_string().into_bytes()
            } else if path.ends_with("/audio/speech") {
                if serde_json::from_slice::<Value>(&body).unwrap_or_default()["input"]
                    == "Fail synthesis."
                {
                    return Vec::new();
                }
                TTS_BYTES.to_vec()
            } else {
                b"{}".to_vec()
            }
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok((format!("http://{addr}"), hits))
}

#[derive(Default)]
struct FakeAgent {
    status: String,
    prompts: Vec<String>,
    cancels: usize,
    /// `agent.voice_mode.set` calls.
    modes: Vec<Value>,
    /// A turn runs: prompts queue behind it.
    turn_running: bool,
    /// `agent.queue.promote` calls.
    promotes: Vec<Value>,
}

type Agent = Arc<Mutex<FakeAgent>>;

/// A daemon with the built-in speech plugin's engines and a fake `agent.*` for one agent.
async fn daemon(agent: Agent) -> anyhow::Result<(tempfile::TempDir, Ctx)> {
    host(Some(agent), None).await
}

/// `openai` from the built-in speech plugin, and the stand-in `local` turn detector.
fn test_engines() -> Vec<Arc<dyn SpeechEngine>> {
    let http = reqwest::Client::new();
    vec![
        Arc::new(paseo_plugins::builtin::speech::openai::OpenAiEngine::new(
            http,
        )),
        Arc::new(energy_vad::LocalEngine),
    ]
}

/// A daemon as [`daemon`]; with `cluster_name`, also a cluster host (`paseo-cluster`) of that
/// name; without `agent`, no `agent.*` methods.
async fn host(
    agent: Option<Agent>,
    cluster_name: Option<&str>,
) -> anyhow::Result<(tempfile::TempDir, Ctx)> {
    host_with(agent, cluster_name, test_engines()).await
}

const NO_KEYS: &str = "[dictation]\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\n[llm]\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\n";

async fn host_with(
    agent: Option<Agent>,
    cluster_name: Option<&str>,
    engines: Vec<Arc<dyn SpeechEngine>>,
) -> anyhow::Result<(tempfile::TempDir, Ctx)> {
    host_with_config(agent, cluster_name, engines, NO_KEYS).await
}

async fn host_with_config(
    agent: Option<Agent>,
    cluster_name: Option<&str>,
    engines: Vec<Arc<dyn SpeechEngine>>,
    toml: &str,
) -> anyhow::Result<(tempfile::TempDir, Ctx)> {
    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("config.toml"), toml)?;
    let mut config = Config::load(dir.path())?;
    if let Some(name) = cluster_name {
        config.host_name = Some(name.into());
        config.server.listen = "127.0.0.1:0".into();
    }
    let ctx = Ctx::with_db(config, Db::open_in_memory()?)?;
    paseo_core::secrets::use_sqlite(&ctx);
    ctx.services
        .put(Arc::new(paseo_plugin::SpeechEngines(engines)));
    let mut reg = ctx.new_registry();
    if cluster_name.is_some() {
        paseo_cluster::init(&ctx, &mut reg).await?;
    }
    paseo_core::agent_api::register_events(&mut reg);
    paseo_extras::init(&ctx, &mut reg).await?;
    if let Some(agent) = agent {
        fake_agent(&mut reg, agent);
    }
    ctx.install_registry(reg);
    if cluster_name.is_some() {
        paseo_cluster::start(&ctx).await?;
    }
    paseo_extras::start(&ctx).await?;
    Ok((dir, ctx))
}

fn fake_agent(reg: &mut paseo_core::Registry, agent: Agent) {
    let a = agent.clone();
    reg.method(
        "agent.get",
        MethodOpts::agent("fake").permission(Permission::WorkspaceRead),
        move |_req, p: Value| {
            let a = a.clone();
            async move {
                if p["id"] != AGENT {
                    return Err(ApiError::not_found("no such agent"));
                }
                let status = paseo_core::lock(&a).status.clone();
                Ok(json!({"id": AGENT, "status": status}))
            }
        },
    );
    let a = agent.clone();
    reg.method(
        "agent.prompt",
        MethodOpts::agent("fake").permission(Permission::WorkspaceWrite),
        move |_req, p: Value| {
            let a = a.clone();
            async move {
                let text = p["text"].as_str().unwrap_or_default().to_string();
                let mut a = paseo_core::lock(&a);
                a.prompts.push(text);
                let n = a.prompts.len();
                Ok(if a.turn_running {
                    json!({"prompt": format!("p{n}"), "queued": true, "position": 1})
                } else {
                    json!({"prompt": format!("p{n}"), "queued": false, "position": 0})
                })
            }
        },
    );
    let a = agent.clone();
    reg.method(
        "agent.queue.promote",
        MethodOpts::client("fake"),
        move |_req, p: Value| {
            let a = a.clone();
            async move {
                paseo_core::lock(&a).promotes.push(p);
                Ok(json!({"queue": []}))
            }
        },
    );
    let a = agent.clone();
    reg.method(
        "agent.voice_mode.set",
        MethodOpts::internal("fake"),
        move |_req, p: Value| {
            let a = a.clone();
            async move {
                paseo_core::lock(&a).modes.push(p);
                Ok(json!({"ok": true}))
            }
        },
    );
    let a = agent;
    reg.method(
        "agent.cancel",
        MethodOpts::agent("fake").permission(Permission::WorkspaceWrite),
        move |_req, _p: Value| {
            let a = a.clone();
            async move {
                let mut a = paseo_core::lock(&a);
                a.cancels += 1;
                a.status = "idle".into();
                Ok(json!({"ok": true}))
            }
        },
    );
}

async fn serve(ctx: &Ctx) -> anyhow::Result<String> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("ws://{}/ws", listener.local_addr()?);
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    Ok(url)
}

async fn enable_voice(client: &Client, base: &str) -> anyhow::Result<()> {
    client
        .call(
            "speech.settings.patch",
            json!({"patch": {"voiceMode": {"enabled": true,
                "stt": {"provider": "openai", "apiKey": "k", "baseUrl": base},
                "tts": {"provider": "openai", "apiKey": "k", "baseUrl": base}}}}),
            None,
        )
        .await?;
    Ok(())
}

fn tone(ms: u32, amplitude: f64) -> Vec<u8> {
    let n = (RATE * ms / 1000) as usize;
    (0..n)
        .flat_map(|i| {
            let t = i as f64 / f64::from(RATE);
            let v = (amplitude * 32767.0 * (2.0 * std::f64::consts::PI * 220.0 * t).sin()) as i16;
            v.to_le_bytes()
        })
        .collect()
}

async fn upload(client: &Client, channel: u16, audio: &[u8]) -> anyhow::Result<()> {
    // 100 ms chunks, like the app's recorder.
    for chunk in audio.chunks(3200) {
        client
            .upload(channel, bytes::Bytes::copy_from_slice(chunk), false)
            .await?;
    }
    Ok(())
}

/// The next event named `name`, skipping others (5s budget).
async fn next_event(
    rx: &mut mpsc::UnboundedReceiver<CallEvent>,
    name: &str,
) -> anyhow::Result<Value> {
    next_event_within(rx, name, Duration::from_secs(5)).await
}

async fn next_event_within(
    rx: &mut mpsc::UnboundedReceiver<CallEvent>,
    name: &str,
    budget: Duration,
) -> anyhow::Result<Value> {
    tokio::time::timeout(budget, async {
        while let Some(e) = rx.recv().await {
            if e.event == name {
                return Ok(e.data);
            }
        }
        anyhow::bail!("events ended before {name}")
    })
    .await
    .map_err(|_| anyhow::anyhow!("no {name} event"))?
}

fn agent_caller() -> Caller {
    Caller::Agent {
        name: "voice agent".into(),
        agent_id: AGENT.into(),
        workspace_id: "wks_1".into(),
        host: "local".into(),
        account_id: None,
        grants: None,
    }
}

#[tokio::test]
async fn voice_mode_over_websocket() -> anyhow::Result<()> {
    let (url, hits) = mock().await?;
    let agent: Agent = Arc::new(Mutex::new(FakeAgent {
        status: "idle".into(),
        ..FakeAgent::default()
    }));
    let (_dir, ctx) = daemon(agent.clone()).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (_, token) = ctx.auth.issue_client("test").await?;
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    let client = Arc::new(Client::connect(&format!("ws://{addr}/ws"), &token).await?);
    assert!(client.welcome.capabilities.iter().any(|c| c == "speech"));

    // Voice mode is opt-in: off until the settings turn it on.
    let r = client.call("speech.readiness", json!({}), None).await?;
    assert_eq!(r["realtimeVoice"]["reasonCode"], "disabled");
    let e = client
        .call("voice.start", json!({"agent": AGENT}), None)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("voice.start ran while voice mode was off"))?;
    assert_eq!(e.code, "failed_precondition");
    assert_eq!(
        e.data.as_ref().map(|d| &d["reasonCode"]),
        Some(&json!("disabled"))
    );

    // Without keys the OpenAI engine is not ready.
    client
        .call(
            "speech.settings.patch",
            json!({"patch": {"voiceMode": {"enabled": true, "stt": {"provider": "openai"}, "tts": {"provider": "openai"}}}}),
            None,
        )
        .await?;
    let r = client.call("speech.readiness", json!({}), None).await?;
    if std::env::var_os("OPENAI_API_KEY").is_none()
        && std::env::var_os("OPENAI_STT_API_KEY").is_none()
    {
        assert_eq!(r["realtimeVoice"]["reasonCode"], "stt_unavailable");
    }

    let base = format!("{url}/v1");
    let s = client
        .call(
            "speech.settings.patch",
            json!({"patch": {"voiceMode": {
                "stt": {"apiKey": "sk-stt", "baseUrl": base},
                "tts": {"apiKey": "sk-tts", "baseUrl": base, "voice": "nova"},
            }}}),
            None,
        )
        .await?;
    let vm = &s["features"]["voiceMode"];
    assert_eq!(vm["enabled"], true);
    assert_eq!(vm["stt"]["hasApiKey"], true);
    assert_eq!(vm["tts"]["voice"], "nova");
    assert!(
        vm["stt"].get("apiKey").is_none(),
        "keys are never read back"
    );
    assert_eq!(vm["turnDetection"], Value::Null);
    let r = client.call("speech.readiness", json!({}), None).await?;
    assert_eq!(r["realtimeVoice"]["reasonCode"], "ready", "{r}");

    // Start: the first event names the session and its upload channel.
    let (tx, mut rx) = mpsc::unbounded_channel();
    let c = client.clone();
    let call = tokio::spawn(async move {
        c.call_with_events("voice.start", json!({"agent": AGENT}), None, tx)
            .await
    });
    let started = next_event(&mut rx, "started").await?;
    let session = started["session"].clone();
    let channel = started["channel"]
        .as_u64()
        .and_then(|c| u16::try_from(c).ok())
        .ok_or_else(|| anyhow::anyhow!("no channel"))?;
    assert_eq!(started["agentId"], AGENT);
    // `speak` is approved while voice mode talks to the agent.
    assert_eq!(
        paseo_core::lock(&agent).modes,
        vec![json!({"id": AGENT, "enabled": true})]
    );

    // One utterance: quiet, speech, then silence long enough to end the turn.
    let mut audio = tone(500, 0.0005);
    audio.extend(tone(1500, 0.3));
    audio.extend(tone(1500, 0.0005));
    upload(&client, channel, &audio).await?;
    assert_eq!(
        next_event(&mut rx, "voice_input_state").await?,
        json!({"isSpeaking": true})
    );
    assert_eq!(
        next_event(&mut rx, "voice_input_state").await?,
        json!({"isSpeaking": false})
    );
    let t = next_event(&mut rx, "transcription_result").await?;
    assert_eq!(t["text"], "hello world");
    let transcribe = paseo_core::lock(&hits)
        .iter()
        .find(|h| h.path == "/v1/audio/transcriptions")
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("no transcription request"))?;
    assert_eq!(
        transcribe
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some("Bearer sk-stt")
    );
    assert!(String::from_utf8_lossy(&transcribe.body).contains("whisper-1"));
    for _ in 0..50 {
        if !paseo_core::lock(&agent).prompts.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let prompt = paseo_core::lock(&agent)
        .prompts
        .first()
        .cloned()
        .unwrap_or_default();
    assert!(prompt.starts_with("<paseo_voice_mode>"), "{prompt}");
    assert!(
        prompt.contains("<spoken-input>\nhello world\n</spoken-input>"),
        "{prompt}"
    );

    // The agent answers with speak: two groups may queue before the first playback confirmation.
    let c = ctx.clone();
    let speak = tokio::spawn(async move {
        c.call(
            &agent_caller(),
            None,
            "voice.speak",
            json!({"text": "First sentence. Second one. Third one."}),
        )
        .await
    });
    let first = next_event(&mut rx, "audio_output").await?;
    let second = next_event(&mut rx, "audio_output").await?;
    assert_ne!(first["groupId"], second["groupId"]);
    assert!(
        tokio::time::timeout(
            Duration::from_millis(150),
            next_event(&mut rx, "audio_output")
        )
        .await
        .is_err()
    );
    client
        .call(
            "voice.played",
            json!({"session": session, "id": first["id"]}),
            None,
        )
        .await?;
    let third = next_event(&mut rx, "audio_output").await?;
    for out in [second, third] {
        assert_eq!(out["isVoiceMode"], true);
        assert_eq!(out["isLastChunk"], true);
        assert_eq!(out["format"], "pcm");
        assert_eq!(
            base64::engine::general_purpose::STANDARD
                .decode(out["audio"].as_str().unwrap_or_default())?,
            TTS_BYTES
        );
        assert!(!speak.is_finished(), "speak waits for playback");
        client
            .call(
                "voice.played",
                json!({"session": session, "id": out["id"]}),
                None,
            )
            .await?;
    }
    assert_eq!(speak.await??, json!({"ok": true}));
    let said = next_event(&mut rx, "activity_log").await?;
    let said = if said["type"] == "assistant" {
        said
    } else {
        next_event(&mut rx, "activity_log").await?
    };
    assert_eq!(said["content"], "First sentence. Second one. Third one.");
    let tts: Vec<Value> = paseo_core::lock(&hits)
        .iter()
        .filter(|h| h.path == "/v1/audio/speech")
        .map(|h| serde_json::from_slice(&h.body).unwrap_or_default())
        .collect();
    assert_eq!(tts.len(), 3);
    assert_eq!(tts[0]["input"], "First sentence.");
    assert_eq!(tts[0]["voice"], "nova");

    // The failure of a later sentence must not end speak while earlier audio plays.
    let c = ctx.clone();
    let speak = tokio::spawn(async move {
        c.call(
            &agent_caller(),
            None,
            "voice.speak",
            json!({"text": "Still playing. Fail synthesis."}),
        )
        .await
    });
    let out = next_event(&mut rx, "audio_output").await?;
    let error = next_event(&mut rx, "activity_log").await?;
    assert_eq!(error["type"], "error");
    assert!(!speak.is_finished());
    client
        .call(
            "voice.played",
            json!({"session": session, "id": out["id"]}),
            None,
        )
        .await?;
    assert!(
        tokio::time::timeout(Duration::from_secs(5), speak)
            .await??
            .is_err()
    );

    // Barge-in: speech while the agent talks stops playback and cancels its turn.
    paseo_core::lock(&agent).status = "running".into();
    let c = ctx.clone();
    let speak = tokio::spawn(async move {
        c.call(
            &agent_caller(),
            None,
            "voice.speak",
            json!({"text": "A long answer. Still speaking. Never sent."}),
        )
        .await
    });
    next_event(&mut rx, "audio_output").await?;
    next_event(&mut rx, "audio_output").await?;
    upload(&client, channel, &tone(1200, 0.3)).await?;
    assert_eq!(
        next_event(&mut rx, "voice_input_state").await?,
        json!({"isSpeaking": true})
    );
    let r = tokio::time::timeout(Duration::from_secs(5), speak).await???;
    assert_eq!(
        r,
        json!({"ok": true}),
        "an interrupted speak is not an error"
    );
    assert_eq!(paseo_core::lock(&agent).cancels, 1);

    // Stop ends the call; speak then has no session.
    client
        .call("voice.stop", json!({"session": session}), None)
        .await?;
    let done = tokio::time::timeout(Duration::from_secs(5), call).await???;
    assert_eq!(done, json!({"ok": true}));
    // Playback the app reports after the session ended is ignored (TS `handleAudioPlayed`).
    client
        .call(
            "voice.played",
            json!({"session": session, "id": "aud_late:0"}),
            None,
        )
        .await?;
    // The agent hears voice mode is off on its next prompt, as TS rewrites its system prompt.
    let modes = until_modes(&agent, 2).await?;
    assert_eq!(
        modes[1],
        json!({"id": AGENT, "enabled": false, "instructions": "<paseo_voice_mode>\nPaseo voice mode is now off. Ignore any earlier Paseo voice mode instructions in this thread.\n</paseo_voice_mode>"})
    );
    let e = ctx
        .call(
            &agent_caller(),
            None,
            "voice.speak",
            json!({"text": "hello"}),
        )
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("speak worked without a voice session"))?;
    assert!(e.message.contains("No speak handler"), "{}", e.message);
    Ok(())
}

#[tokio::test]
async fn closing_the_socket_ends_voice_mode() -> anyhow::Result<()> {
    let (url, _hits) = mock().await?;
    let agent: Agent = Arc::new(Mutex::new(FakeAgent {
        status: "idle".into(),
        ..FakeAgent::default()
    }));
    let (_dir, ctx) = daemon(agent.clone()).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (_, token) = ctx.auth.issue_client("test").await?;
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    let client = Arc::new(Client::connect(&format!("ws://{addr}/ws"), &token).await?);
    let base = format!("{url}/v1");
    client
        .call(
            "speech.settings.patch",
            json!({"patch": {"voiceMode": {"enabled": true,
                "stt": {"provider": "openai", "apiKey": "k", "baseUrl": base},
                "tts": {"provider": "openai", "apiKey": "k", "baseUrl": base}}}}),
            None,
        )
        .await?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let c = client.clone();
    tokio::spawn(async move {
        c.call_with_events("voice.start", json!({"agent": AGENT}), None, tx)
            .await
    });
    next_event(&mut rx, "started").await?;
    client.close();
    for _ in 0..100 {
        let r = ctx
            .call(&agent_caller(), None, "voice.speak", json!({"text": "hi"}))
            .await;
        if r.as_ref()
            .is_err_and(|e| e.message.contains("No speak handler"))
        {
            // Nothing was said, so the agent never heard voice mode was on: no instructions.
            let modes = until_modes(&agent, 2).await?;
            assert_eq!(modes[1], json!({"id": AGENT, "enabled": false}));
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    anyhow::bail!("the voice session outlived its socket")
}

/// The fake agent's `agent.voice_mode.set` calls, once there are `n`.
async fn until_modes(agent: &Agent, n: usize) -> anyhow::Result<Vec<Value>> {
    for _ in 0..100 {
        let modes = paseo_core::lock(agent).modes.clone();
        if modes.len() >= n {
            return Ok(modes);
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    anyhow::bail!("agent.voice_mode.set was called fewer than {n} times")
}

/// Voice mode runs on the host the app is connected to; the agent may run on another cluster
/// host. Its prompts go there, and its `speak` calls there come back to the voice session.
#[tokio::test]
async fn voice_mode_with_an_agent_on_another_host() -> anyhow::Result<()> {
    let (url, _hits) = mock().await?;
    let agent: Agent = Arc::new(Mutex::new(FakeAgent {
        status: "idle".into(),
        ..FakeAgent::default()
    }));
    let (_da, a) = host(None, Some("alpha")).await?;
    let (_db, b) = host(Some(agent.clone()), Some("beta")).await?;
    let (a_url, b_url) = (serve(&a).await?, serve(&b).await?);
    let local = Caller::client("t");
    a.call(
        &local,
        None,
        "cluster.create",
        json!({"name": "home", "address": a_url}),
    )
    .await?;
    let code = a.call(&local, None, "cluster.invite", Value::Null).await?["code"].clone();
    b.call(
        &local,
        None,
        "cluster.join",
        json!({"code": code, "self_address": b_url}),
    )
    .await?;
    let mut linked = false;
    for _ in 0..400 {
        let hosts = a.call(&local, None, "host.list", Value::Null).await?;
        let hosts = hosts.as_array().cloned().unwrap_or_default();
        if hosts.len() == 2 && hosts.iter().all(|h| h["reachable"] == json!(true)) {
            linked = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(linked, "cluster never became reachable");

    let (_, token) = a.auth.issue_client("test").await?;
    let client = Arc::new(Client::connect(&a_url, &token).await?);
    enable_voice(&client, &format!("{url}/v1")).await?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let c = client.clone();
    let host_b = b.host_id.clone();
    tokio::spawn(async move {
        c.call_with_events(
            "voice.start",
            json!({"agent": AGENT, "host": host_b}),
            None,
            tx,
        )
        .await
    });
    let started = next_event(&mut rx, "started").await?;
    let channel = started["channel"]
        .as_u64()
        .and_then(|c| u16::try_from(c).ok())
        .ok_or_else(|| anyhow::anyhow!("no channel"))?;

    let mut audio = tone(500, 0.0005);
    audio.extend(tone(1500, 0.3));
    audio.extend(tone(1500, 0.0005));
    upload(&client, channel, &audio).await?;
    assert_eq!(
        next_event(&mut rx, "transcription_result").await?["text"],
        "hello world"
    );
    for _ in 0..100 {
        if !paseo_core::lock(&agent).prompts.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        paseo_core::lock(&agent).prompts.len(),
        1,
        "the prompt reached beta's agent"
    );

    // The agent speaks on beta; the audio plays on alpha's socket.
    let b2 = b.clone();
    let speak = tokio::spawn(async move {
        let caller = Caller::Agent {
            name: "voice agent".into(),
            agent_id: AGENT.into(),
            workspace_id: "wks_1".into(),
            host: b2.host_id.clone(),
            account_id: None,
            grants: None,
        };
        b2.call(
            &caller,
            None,
            "voice.speak",
            json!({"text": "Hello from beta."}),
        )
        .await
    });
    let out = next_event(&mut rx, "audio_output").await?;
    client
        .call(
            "voice.played",
            json!({"session": started["session"], "id": out["id"]}),
            None,
        )
        .await?;
    let r = tokio::time::timeout(Duration::from_secs(5), speak).await???;
    assert_eq!(r, json!({"ok": true}));
    a.cancel.cancel();
    b.cancel.cancel();
    Ok(())
}

/// A daemon whose `local` engine is the built-in one, downloading from `archives`. The speech
/// worker never starts: these checks need no model to run.
async fn local_host(archives: &str) -> anyhow::Result<(tempfile::TempDir, Ctx, Arc<Client>)> {
    let models = tempfile::tempdir()?;
    let library = paseo_speech_local::ModelLibrary::with_base_url(
        models.path().to_path_buf(),
        reqwest::Client::new(),
        archives.to_string(),
    );
    let worker = paseo_speech_local::WorkerCommand {
        program: "/nonexistent/paseo-speech-worker".into(),
        installed: None,
        args: Vec::new(),
    };
    let local = paseo_plugins::builtin::speech::local::LocalEngine::new(
        paseo_speech_local::LocalSpeech::new(library, worker),
    );
    let engines: Vec<Arc<dyn SpeechEngine>> = vec![Arc::new(local)];
    let agent: Agent = Arc::new(Mutex::new(FakeAgent {
        status: "idle".into(),
        ..FakeAgent::default()
    }));
    let (dir, ctx) = host_with(Some(agent), None, engines).await?;
    // The models directory lives as long as the daemon's.
    std::mem::forget(models);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (_, token) = ctx.auth.issue_client("test").await?;
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    let client = Arc::new(Client::connect(&format!("ws://{addr}/ws"), &token).await?);
    Ok((dir, ctx, client))
}

/// Serves junk for every archive once `open` is set, so downloads hang until then and then fail.
async fn archive_server() -> anyhow::Result<(String, tokio::sync::watch::Sender<bool>)> {
    let (open, gate) = tokio::sync::watch::channel(false);
    let app = axum::Router::new().fallback(move || {
        let mut gate = gate.clone();
        async move {
            let _ = gate.wait_for(|open| *open).await;
            "not a model archive"
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok((format!("http://{addr}"), open))
}

#[tokio::test]
async fn local_speech_is_the_default_and_downloads_its_models() -> anyhow::Result<()> {
    let (archives, open) = archive_server().await?;
    let (_dir, _ctx, client) = local_host(&archives).await?;
    const STT: &str = "parakeet-tdt-0.6b-v2-int8";
    const TTS: &str = "kokoro-en-v0_19";

    // Voice mode off: no model is needed.
    let r = client.call("speech.readiness", json!({}), None).await?;
    assert_eq!(r["requiredLocalModelIds"], json!([]));
    assert_eq!(r["voiceFeature"]["reasonCode"], "ready");
    let list = client
        .call("speech.local_models.list", json!({}), None)
        .await?;
    let models = list["models"].as_array().cloned().unwrap_or_default();
    assert_eq!(models.len(), 19);
    let stt = models
        .iter()
        .find(|m| m["id"] == STT)
        .cloned()
        .unwrap_or_default();
    assert_eq!(stt["kind"], "stt");
    assert_eq!(stt["isDefault"], true);
    assert_eq!(stt["inUse"], false);
    assert_eq!(stt["status"], "not_installed");
    assert_eq!(stt["downloadSizeBytes"], 482_440_461u64);

    // On with the defaults: every part is `local`, and its models download in the background.
    let s = client
        .call(
            "speech.settings.patch",
            json!({"patch": {"voiceMode": {"enabled": true}}}),
            None,
        )
        .await?;
    assert_eq!(s["features"]["voiceMode"]["stt"]["provider"], "local");
    assert_eq!(s["features"]["voiceMode"]["tts"]["provider"], "local");
    let r = client.call("speech.readiness", json!({}), None).await?;
    assert_eq!(r["requiredLocalModelIds"], json!([STT, TTS]));
    assert_eq!(r["missingLocalModelIds"], json!([STT, TTS]));
    assert_eq!(r["realtimeVoice"]["reasonCode"], "ready");
    assert_eq!(
        r["voiceFeature"]["reasonCode"], "model_download_in_progress",
        "{r}"
    );
    assert_eq!(r["voiceFeature"]["retryable"], true);
    assert_eq!(r["download"]["inProgress"], true);
    let e = client
        .call("voice.start", json!({"agent": AGENT}), None)
        .await
        .err()
        .ok_or_else(|| anyhow::anyhow!("voice.start ran without its models"))?;
    assert_eq!(e.code, "failed_precondition");
    let data = e.data.unwrap_or_default();
    assert_eq!(data["reasonCode"], "model_download_in_progress");
    assert_eq!(data["missingModelIds"], json!([STT, TTS]));
    let list = client
        .call("speech.local_models.list", json!({}), None)
        .await?;
    let stt = list["models"]
        .as_array()
        .and_then(|m| m.iter().find(|m| m["id"] == STT).cloned())
        .unwrap_or_default();
    assert_eq!(stt["inUse"], true);
    assert_eq!(stt["status"], "downloading");

    // A model in use cannot be deleted.
    let e = client
        .call("speech.local_models.delete", json!({"modelId": TTS}), None)
        .await
        .err()
        .map(|e| e.message);
    assert_eq!(
        e.as_deref(),
        Some(
            "kokoro-en-v0_19 is selected for dictation or voice mode. Choose another model first."
        )
    );

    // The archive is not the catalog's: the download fails, and readiness says so.
    open.send_replace(true);
    let mut r = Value::Null;
    for _ in 0..200 {
        r = client.call("speech.readiness", json!({}), None).await?;
        if r["download"]["inProgress"] == false {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        r["voiceFeature"]["reasonCode"], "model_download_failed",
        "{r}"
    );
    assert!(
        r["voiceFeature"]["message"]
            .as_str()
            .is_some_and(|m| m.contains("Model archive size mismatch")),
        "{r}"
    );
    assert_eq!(r["voiceFeature"]["missingModelIds"], json!([STT, TTS]));

    // Model ids are checked against the catalog.
    let e = client
        .call(
            "speech.settings.patch",
            json!({"patch": {"voiceMode": {"stt": {"model": "nope"}}}}),
            None,
        )
        .await
        .err()
        .map(|e| e.message);
    assert_eq!(
        e.as_deref(),
        Some("Unknown local speech-to-text model: nope")
    );
    // Picking another model clears the failure and fetches the new selection.
    client
        .call(
            "speech.settings.patch",
            json!({"patch": {"voiceMode": {"stt": {"model": "whisper-tiny-en"}}}}),
            None,
        )
        .await?;
    let r = client.call("speech.readiness", json!({}), None).await?;
    assert_eq!(r["requiredLocalModelIds"], json!(["whisper-tiny-en", TTS]));

    // A download asked for directly answers at once; the list follows it.
    client
        .call(
            "speech.local_models.download",
            json!({"modelId": "piper-de-thorsten"}),
            None,
        )
        .await?;
    let mut status = Value::Null;
    for _ in 0..200 {
        let list = client
            .call("speech.local_models.list", json!({}), None)
            .await?;
        status = list["models"]
            .as_array()
            .and_then(|m| m.iter().find(|m| m["id"] == "piper-de-thorsten").cloned())
            .unwrap_or_default();
        if status["status"] == "failed" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(status["status"], "failed", "{status}");
    assert_eq!(status["inUse"], false);
    client
        .call(
            "speech.local_models.delete",
            json!({"modelId": "piper-de-thorsten"}),
            None,
        )
        .await?;
    let e = client
        .call(
            "speech.local_models.download",
            json!({"modelId": "nope"}),
            None,
        )
        .await
        .err()
        .map(|e| e.message);
    assert_eq!(e.as_deref(), Some("Unknown local speech model: nope"));
    Ok(())
}

/// Voice mode on the built-in `local` engine with real models in the speech worker: Piper's
/// spoken sentence goes in as microphone audio, Silero finds the turn, Whisper transcribes it for
/// the agent, and the agent's `speak` comes back as Piper audio. Needs the models in
/// `PASEO_TEST_SPEECH_MODELS` (see `paseo-speech-local`'s worker test, which downloads them) and
/// the worker binary in `PASEO_SPEECH_WORKER` (`target/debug/paseo-speech-worker`).
#[tokio::test]
async fn voice_mode_on_local_models() -> anyhow::Result<()> {
    let (Some(models), Some(worker)) = (
        std::env::var_os("PASEO_TEST_SPEECH_MODELS"),
        std::env::var_os("PASEO_SPEECH_WORKER"),
    ) else {
        eprintln!("PASEO_TEST_SPEECH_MODELS or PASEO_SPEECH_WORKER is not set; skipping");
        return Ok(());
    };
    const STT: &str = "whisper-tiny-en";
    const TTS: &str = "piper-en-us-libritts-r";
    // Models load in the worker, and a busy machine slows that.
    const SLOW: Duration = Duration::from_secs(60);
    let library = paseo_speech_local::ModelLibrary::new(models.into(), reqwest::Client::new());
    let speech = paseo_speech_local::LocalSpeech::new(
        library,
        paseo_speech_local::WorkerCommand {
            program: worker.into(),
            installed: None,
            args: Vec::new(),
        },
    );
    let local = paseo_plugins::builtin::speech::local::LocalEngine::new(speech.clone());
    let agent: Agent = Arc::new(Mutex::new(FakeAgent {
        status: "idle".into(),
        ..FakeAgent::default()
    }));
    let (_dir, ctx) = host_with(Some(agent.clone()), None, vec![Arc::new(local)]).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (_, token) = ctx.auth.issue_client("test").await?;
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    let client = Arc::new(Client::connect(&format!("ws://{addr}/ws"), &token).await?);
    client
        .call(
            "speech.settings.patch",
            json!({"patch": {"voiceMode": {"enabled": true,
                "stt": {"model": STT}, "tts": {"model": TTS}}}}),
            None,
        )
        .await?;
    let r = client.call("speech.readiness", json!({}), None).await?;
    assert_eq!(r["voiceFeature"]["reasonCode"], "ready", "{r}");
    assert_eq!(r["realtimeVoice"]["reasonCode"], "ready", "{r}");

    // The microphone audio: Piper's sentence at 16 kHz between silences.
    let (pcm, rate) = speech
        .synthesize(TTS, "Please open the readme file.", 0, 1.0)
        .await?;
    let said: Vec<i16> = pcm
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| i16::from_le_bytes(*b))
        .collect();
    let n = (said.len() as u64 * u64::from(RATE) / u64::from(rate)) as usize;
    let mut audio: Vec<u8> = vec![0; 16_000];
    audio.extend((0..n).flat_map(|i| {
        let src = (i as u64 * u64::from(rate) / u64::from(RATE)) as usize;
        said[src.min(said.len() - 1)].to_le_bytes()
    }));
    audio.extend(vec![0u8; 64_000]);

    let (tx, mut rx) = mpsc::unbounded_channel();
    let c = client.clone();
    tokio::spawn(async move {
        c.call_with_events("voice.start", json!({"agent": AGENT}), None, tx)
            .await
    });
    let started = next_event_within(&mut rx, "started", SLOW).await?;
    let session = started["session"].clone();
    let channel = started["channel"]
        .as_u64()
        .and_then(|c| u16::try_from(c).ok())
        .ok_or_else(|| anyhow::anyhow!("no channel"))?;
    upload(&client, channel, &audio).await?;
    assert_eq!(
        next_event_within(&mut rx, "voice_input_state", SLOW).await?,
        json!({"isSpeaking": true})
    );
    let t = tokio::time::timeout(SLOW, async {
        loop {
            let t = next_event_within(&mut rx, "transcription_result", SLOW).await?;
            if t["text"] != "" {
                return anyhow::Ok(t);
            }
        }
    })
    .await??;
    let text = t["text"].as_str().unwrap_or_default().to_lowercase();
    assert!(text.contains("readme") || text.contains("read me"), "{t}");

    // The reply in the local voice.
    let c = ctx.clone();
    let speak = tokio::spawn(async move {
        c.call(
            &agent_caller(),
            None,
            "voice.speak",
            json!({"text": "Opening it now."}),
        )
        .await
    });
    let out = next_event_within(&mut rx, "audio_output", SLOW).await?;
    assert!(
        out["format"]
            .as_str()
            .is_some_and(|f| f.starts_with("pcm;rate=")),
        "{out}"
    );
    client
        .call(
            "voice.played",
            json!({"session": session, "id": out["id"]}),
            None,
        )
        .await?;
    assert_eq!(speak.await??, json!({"ok": true}));
    Ok(())
}

/// A fake Groq: `/audio/speech` answers WAV of `n` samples per character and
/// `/audio/transcriptions` "hello groq" while `limited` is off, a 429 or model terms rejection while it is on.
async fn groq_mock(
    reject_terms: bool,
) -> anyhow::Result<(String, Hits, Arc<std::sync::atomic::AtomicBool>)> {
    let hits: Hits = Arc::default();
    let limited = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (h, l) = (hits.clone(), limited.clone());
    let app = axum::Router::new().fallback(move |uri: Uri, headers: HeaderMap, body: Bytes| {
        let (h, l) = (h.clone(), l.clone());
        async move {
            paseo_core::lock(&h).push(Hit {
                path: uri.path().to_string(),
                headers,
                body: body.clone(),
            });
            if l.load(std::sync::atomic::Ordering::SeqCst) {
                if reject_terms {
                    return axum::response::Response::builder().status(400)
                        .header("content-type", "application/json")
                        .body(axum::body::Body::from(r#"{"error":{"message":"The model requires terms acceptance."}}"#))
                        .unwrap_or_default();
                }
                return axum::response::Response::builder()
                    .status(429)
                    .header("retry-after", "30")
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(
                        r#"{"error":{"message":"Rate limit reached for model canopylabs/orpheus-v1-english","type":"tokens"}}"#,
                    ))
                    .unwrap_or_default();
            }
            if uri.path().ends_with("/audio/transcriptions") {
                return axum::response::Response::builder()
                    .header("content-type", "application/json")
                    .body(axum::body::Body::from(r#"{"text":" hello groq "}"#))
                    .unwrap_or_default();
            }
            let req: Value = serde_json::from_slice(&body).unwrap_or_default();
            let chars = req["input"].as_str().map_or(0, |t| t.chars().count());
            let pcm: Vec<u8> = (0..chars).flat_map(|_| [7u8, 0]).collect();
            axum::response::Response::builder()
                .header("content-type", "audio/wav")
                .body(axum::body::Body::from(
                    paseo_plugins::builtin::speech::openai::wav(&pcm, 24_000),
                ))
                .unwrap_or_default()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok((format!("http://{addr}/openai/v1"), hits, limited))
}

#[tokio::test]
async fn groq_text_to_speech_with_the_host_groq_key() -> anyhow::Result<()> {
    groq_playback(false).await
}

#[tokio::test]
async fn groq_text_to_speech_terms_rejection_plays_local_audio() -> anyhow::Result<()> {
    groq_playback(true).await
}

async fn groq_playback(reject_terms: bool) -> anyhow::Result<()> {
    let (openai, _) = mock().await?;
    let (groq, groq_hits, limited) = groq_mock(reject_terms).await?;
    let mut engines = test_engines();
    engines.push(Arc::new(
        paseo_plugins::builtin::speech::groq::GroqEngine::new(reqwest::Client::new()),
    ));
    let agent: Agent = Arc::new(Mutex::new(FakeAgent {
        status: "idle".into(),
        ..FakeAgent::default()
    }));
    let (_dir, ctx) = host_with(Some(agent), None, engines).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let (_, token) = ctx.auth.issue_client("test").await?;
    tokio::spawn(paseo_core::server::serve_on(ctx.clone(), listener));
    let client = Arc::new(Client::connect(&format!("ws://{addr}/ws"), &token).await?);
    assert!(
        client
            .welcome
            .capabilities
            .iter()
            .any(|c| c == "speech.groq"),
        "{:?}",
        client.welcome.capabilities
    );

    let base = format!("{openai}/v1");
    let s = client
        .call(
            "speech.settings.patch",
            json!({"patch": {"voiceMode": {"enabled": true,
                "stt": {"provider": "openai", "apiKey": "k", "baseUrl": base},
                "tts": {"provider": "groq", "baseUrl": groq, "voice": "hannah"}}}}),
            None,
        )
        .await?;
    assert_eq!(s["features"]["voiceMode"]["tts"]["provider"], "groq");
    assert_eq!(s["features"]["voiceMode"]["tts"]["hasApiKey"], false);
    // Without the host's Groq key, text-to-speech is not ready.
    let r = client.call("speech.readiness", json!({}), None).await?;
    assert_eq!(r["realtimeVoice"]["reasonCode"], "tts_unavailable", "{r}");
    // A groq site has no key of its own.
    let e = client
        .call(
            "speech.settings.patch",
            json!({"patch": {"voiceMode": {"tts": {"apiKey": "gsk-site"}}}}),
            None,
        )
        .await
        .err()
        .map(|e| e.code);
    assert_eq!(e.as_deref(), Some("bad_request"));

    client
        .call("groq.key.set", json!({"key": "gsk-host"}), None)
        .await?;
    let s = client.call("speech.settings.get", json!({}), None).await?;
    assert_eq!(s["features"]["voiceMode"]["tts"]["hasApiKey"], true);
    let r = client.call("speech.readiness", json!({}), None).await?;
    assert_eq!(r["realtimeVoice"]["reasonCode"], "ready", "{r}");

    let (tx, mut rx) = mpsc::unbounded_channel();
    let c = client.clone();
    tokio::spawn(async move {
        c.call_with_events("voice.start", json!({"agent": AGENT}), None, tx)
            .await
    });
    let started = next_event(&mut rx, "started").await?;
    let session = started["session"].clone();

    // One segment longer than Orpheus takes goes out in several requests, played as one.
    let long = format!("{} end", "word ".repeat(50));
    let c = ctx.clone();
    let text = long.clone();
    let speak = tokio::spawn(async move {
        c.call(&agent_caller(), None, "voice.speak", json!({"text": text}))
            .await
    });
    let out = next_event(&mut rx, "audio_output").await?;
    assert_eq!(out["format"], "pcm;rate=24000");
    let audio = base64::engine::general_purpose::STANDARD
        .decode(out["audio"].as_str().unwrap_or_default())?;
    client
        .call(
            "voice.played",
            json!({"session": session, "id": out["id"]}),
            None,
        )
        .await?;
    assert_eq!(speak.await??, json!({"ok": true}));
    let sent: Vec<(Hit, Value)> = paseo_core::lock(&groq_hits)
        .iter()
        .map(|h| {
            (
                h.clone(),
                serde_json::from_slice(&h.body).unwrap_or_default(),
            )
        })
        .collect();
    assert_eq!(sent.len(), 2);
    let sent_chars: usize = sent
        .iter()
        .map(|(_, b)| b["input"].as_str().map_or(0, |t| t.chars().count()))
        .sum();
    assert_eq!(audio.len(), 2 * sent_chars, "the pieces' audio, joined");
    for (hit, body) in &sent {
        assert_eq!(hit.path, "/openai/v1/audio/speech");
        assert_eq!(
            hit.headers
                .get("authorization")
                .and_then(|v| v.to_str().ok()),
            Some("Bearer gsk-host")
        );
        assert_eq!(body["model"], "canopylabs/orpheus-v1-english");
        assert_eq!(body["voice"], "hannah");
        assert_eq!(body["response_format"], "wav");
        assert!(
            body["input"]
                .as_str()
                .is_some_and(|t| t.chars().count() <= 200)
        );
    }

    // On rejection the user hears the default (local) voice and is told why.
    limited.store(true, std::sync::atomic::Ordering::SeqCst);
    let c = ctx.clone();
    let speak = tokio::spawn(async move {
        c.call(
            &agent_caller(),
            None,
            "voice.speak",
            json!({"text": "Still here."}),
        )
        .await
    });
    let note = loop {
        let log = next_event(&mut rx, "activity_log").await?;
        if log["type"] == "system" {
            break log;
        }
    };
    assert!(
        note["content"]
            .as_str()
            .is_some_and(|c| c.contains("default voice")
                && if reject_terms {
                    c.contains("requires terms acceptance")
                } else {
                    c.contains("rate limited") && c.contains("try again in 30s")
                }),
        "{note}"
    );
    let out = next_event(&mut rx, "audio_output").await?;
    assert_eq!(
        base64::engine::general_purpose::STANDARD
            .decode(out["audio"].as_str().unwrap_or_default())?,
        energy_vad::LOCAL_AUDIO
    );
    client
        .call(
            "voice.played",
            json!({"session": session, "id": out["id"]}),
            None,
        )
        .await?;
    assert_eq!(speak.await??, json!({"ok": true}));
    Ok(())
}

/// One quiet-speech-silence utterance, long enough to end the turn.
fn utterance() -> Vec<u8> {
    let mut audio = tone(500, 0.0005);
    audio.extend(tone(1500, 0.3));
    audio.extend(tone(1500, 0.0005));
    audio
}

struct GroqSttHost {
    _dir: tempfile::TempDir,
    _client: Arc<Client>,
    rx: mpsc::UnboundedReceiver<CallEvent>,
    channel: u16,
    hits: Hits,
    limited: Arc<std::sync::atomic::AtomicBool>,
    upload: Arc<Client>,
}

/// A host listening with Groq on the host's Groq key, its `local` engine `local`, in a started
/// voice session.
async fn groq_stt_host(local: Arc<dyn SpeechEngine>) -> anyhow::Result<GroqSttHost> {
    let (openai, _) = mock().await?;
    let (groq, hits, limited) = groq_mock(false).await?;
    let engines: Vec<Arc<dyn SpeechEngine>> = vec![
        Arc::new(paseo_plugins::builtin::speech::openai::OpenAiEngine::new(
            reqwest::Client::new(),
        )),
        local,
        Arc::new(paseo_plugins::builtin::speech::groq::GroqEngine::new(
            reqwest::Client::new(),
        )),
    ];
    let agent: Agent = Arc::new(Mutex::new(FakeAgent {
        status: "idle".into(),
        ..FakeAgent::default()
    }));
    let (dir, ctx) = host_with(Some(agent), None, engines).await?;
    let (_, token) = ctx.auth.issue_client("test").await?;
    let client = Arc::new(Client::connect(&serve(&ctx).await?, &token).await?);

    let base = format!("{openai}/v1");
    let s = client
        .call(
            "speech.settings.patch",
            json!({"patch": {"voiceMode": {"enabled": true,
                "stt": {"provider": "groq", "baseUrl": groq},
                "tts": {"provider": "openai", "apiKey": "k", "baseUrl": base}}}}),
            None,
        )
        .await?;
    assert_eq!(s["features"]["voiceMode"]["stt"]["provider"], "groq");
    assert_eq!(s["features"]["voiceMode"]["stt"]["hasApiKey"], false);
    // Without the host's Groq key, speech-to-text is not ready.
    let r = client.call("speech.readiness", json!({}), None).await?;
    assert_eq!(r["realtimeVoice"]["reasonCode"], "stt_unavailable", "{r}");
    // A groq site has no key of its own.
    let e = client
        .call(
            "speech.settings.patch",
            json!({"patch": {"voiceMode": {"stt": {"apiKey": "gsk-site"}}}}),
            None,
        )
        .await
        .err()
        .map(|e| e.code);
    assert_eq!(e.as_deref(), Some("bad_request"));

    client
        .call("groq.key.set", json!({"key": "gsk-host"}), None)
        .await?;
    let s = client.call("speech.settings.get", json!({}), None).await?;
    assert_eq!(s["features"]["voiceMode"]["stt"]["hasApiKey"], true);
    let r = client.call("speech.readiness", json!({}), None).await?;
    assert_eq!(r["realtimeVoice"]["reasonCode"], "ready", "{r}");

    let (tx, mut rx) = mpsc::unbounded_channel();
    let c = client.clone();
    tokio::spawn(async move {
        c.call_with_events("voice.start", json!({"agent": AGENT}), None, tx)
            .await
    });
    let started = next_event(&mut rx, "started").await?;
    let channel = started["channel"]
        .as_u64()
        .and_then(|c| u16::try_from(c).ok())
        .ok_or_else(|| anyhow::anyhow!("no channel"))?;
    Ok(GroqSttHost {
        _dir: dir,
        upload: client.clone(),
        _client: client,
        rx,
        channel,
        hits,
        limited,
    })
}

#[tokio::test]
async fn groq_speech_to_text_with_the_host_groq_key() -> anyhow::Result<()> {
    let mut h = groq_stt_host(Arc::new(energy_vad::LocalEngineWithStt)).await?;

    // Each finished turn goes out as one request.
    upload(&h.upload, h.channel, &utterance()).await?;
    let t = next_event(&mut h.rx, "transcription_result").await?;
    assert_eq!(t["text"], "hello groq");
    let sent: Vec<Hit> = paseo_core::lock(&h.hits)
        .iter()
        .filter(|h| h.path.ends_with("/audio/transcriptions"))
        .cloned()
        .collect();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].path, "/openai/v1/audio/transcriptions");
    assert_eq!(
        sent[0]
            .headers
            .get("authorization")
            .and_then(|v| v.to_str().ok()),
        Some("Bearer gsk-host")
    );
    let body = String::from_utf8_lossy(&sent[0].body);
    assert!(body.contains("whisper-large-v3-turbo"), "{body}");
    assert!(body.contains("RIFF"), "the turn's audio as WAV");

    // Rate limited: the turn is transcribed locally and the user is told why.
    h.limited.store(true, std::sync::atomic::Ordering::SeqCst);
    upload(&h.upload, h.channel, &utterance()).await?;
    let note = loop {
        let log = next_event(&mut h.rx, "activity_log").await?;
        if log["type"] == "system" && log["content"] != "Transcribing audio..." {
            break log;
        }
    };
    assert!(
        note["content"]
            .as_str()
            .is_some_and(|c| c.contains("Groq speech-to-text is rate limited")
                && c.contains("try again in 30s")
                && c.contains("local model")),
        "{note}"
    );
    let t = next_event(&mut h.rx, "transcription_result").await?;
    assert_eq!(t["text"], energy_vad::LOCAL_TRANSCRIPT);
    Ok(())
}

#[tokio::test]
async fn groq_speech_to_text_rate_limited_without_a_local_model() -> anyhow::Result<()> {
    let mut h = groq_stt_host(Arc::new(energy_vad::LocalEngine)).await?;
    h.limited.store(true, std::sync::atomic::Ordering::SeqCst);
    upload(&h.upload, h.channel, &utterance()).await?;
    let err = loop {
        let log = next_event(&mut h.rx, "activity_log").await?;
        if log["type"] == "error" {
            break log;
        }
    };
    assert_eq!(
        err["content"],
        "Transcription error: Groq speech-to-text is rate limited; try again in 30s \
         (Rate limit reached for model canopylabs/orpheus-v1-english)"
    );
    // As in TS, the failed turn still ends with an empty transcript, so the app listens again.
    let t = next_event(&mut h.rx, "transcription_result").await?;
    assert_eq!(t["text"], "");
    Ok(())
}

/// A turn detector error is logged and the session keeps listening, as in TS.
#[tokio::test]
async fn a_turn_detection_error_keeps_the_session() -> anyhow::Result<()> {
    let mut h = groq_stt_host(Arc::new(energy_vad::LocalEngineFlakyVad)).await?;
    upload(&h.upload, h.channel, &utterance()).await?;
    let err = loop {
        let log = next_event(&mut h.rx, "activity_log").await?;
        if log["type"] == "error" {
            break log;
        }
    };
    assert_eq!(
        err["content"],
        "Voice turn detection failed: detector hiccup"
    );
    let t = next_event(&mut h.rx, "transcription_result").await?;
    assert_eq!(t["text"], "hello groq");
    Ok(())
}

/// Records one dictation clip on `client` and returns `dictation.finish`'s text.
async fn dictate(client: &Client, mime: &str, audio: &[u8]) -> anyhow::Result<String> {
    let s = client
        .call("dictation.start", json!({"mime": mime}), None)
        .await?;
    let channel = s["channel"]
        .as_u64()
        .and_then(|c| u16::try_from(c).ok())
        .ok_or_else(|| anyhow::anyhow!("no channel"))?;
    upload(client, channel, audio).await?;
    client.upload(channel, bytes::Bytes::new(), true).await?;
    let r = client
        .call("dictation.finish", json!({"session": s["session"]}), None)
        .await?;
    Ok(r["text"].as_str().unwrap_or_default().to_string())
}

/// Dictation follows `features.dictation`, like TS: Groq by default (a fork choice) on the
/// host's key; the stored provider's engine otherwise, with no call to Groq; off when disabled.
#[tokio::test]
async fn dictation_uses_the_selected_speech_engine() -> anyhow::Result<()> {
    let (groq, groq_hits) = mock().await?;
    let (openai, openai_hits) = mock().await?;
    let engines: Vec<Arc<dyn SpeechEngine>> = vec![
        Arc::new(paseo_plugins::builtin::speech::openai::OpenAiEngine::new(
            reqwest::Client::new(),
        )),
        Arc::new(energy_vad::LocalEngineWithStt),
    ];
    let toml = format!(
        "[dictation]\nurl = \"{groq}/groq/audio/transcriptions\"\napi_key = \"gsk_test\"\n[llm]\napi_key_env = \"PASEO_TEST_NO_SUCH_KEY\"\n"
    );
    let (_dir, ctx) = host_with_config(None, None, engines, &toml).await?;
    let (_, token) = ctx.auth.issue_client("test").await?;
    let client = Client::connect(&serve(&ctx).await?, &token).await?;
    let pcm = "audio/pcm;rate=16000;bits=16";
    let clip = tone(500, 0.3);

    // The default: Groq, on the host's key, with config.toml's endpoint.
    let s = client.call("speech.settings.get", json!({}), None).await?;
    let d = &s["features"]["dictation"];
    assert_eq!(d["enabled"], true, "{s}");
    assert_eq!(d["stt"]["provider"], "groq", "{s}");
    assert_eq!(d["stt"]["hasApiKey"], true, "{s}");
    let overrides = s["envOverrides"].as_object().cloned().unwrap_or_default();
    assert!(
        !overrides.contains_key("features.dictation.stt.provider")
            && !overrides.contains_key("features.dictation.enabled"),
        "{s}"
    );
    assert_eq!(
        overrides.get("features.dictation.stt.baseUrl"),
        Some(&json!("config.toml [dictation]"))
    );
    assert!(client.welcome.capabilities.iter().any(|c| c == "dictation"));
    assert_eq!(dictate(&client, pcm, &clip).await?, "hello world");
    assert_eq!(
        paseo_core::lock(&groq_hits)
            .pop()
            .map(|h| h.path)
            .as_deref(),
        Some("/groq/audio/transcriptions")
    );

    // A stored provider: its engine transcribes, and Groq hears nothing.
    let s = client
        .call(
            "speech.settings.patch",
            json!({"patch": {"dictation": {"stt": {"provider": "local", "language": "de"}}}}),
            None,
        )
        .await?;
    assert_eq!(s["features"]["dictation"]["stt"]["provider"], "local");
    assert_eq!(s["features"]["dictation"]["stt"]["language"], "de");
    assert_eq!(s["features"]["voiceMode"]["stt"]["provider"], "local");
    assert_eq!(
        dictate(&client, "audio/pcm;rate=48000;bits=16", &clip).await?,
        energy_vad::LOCAL_TRANSCRIPT
    );
    // An engine that takes PCM needs a PCM clip.
    let e = dictate(&client, "audio/ogg", b"OggS")
        .await
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(e.contains("audio/pcm"), "{e}");
    assert!(paseo_core::lock(&groq_hits).is_empty());
    let r = client.call("speech.readiness", json!({}), None).await?;
    assert_eq!(r["dictation"]["reasonCode"], "ready", "{r}");

    // OpenAI with a key of dictation's own; voice mode's site keeps none.
    let base = format!("{openai}/v1");
    let s = client
        .call(
            "speech.settings.patch",
            json!({"patch": {"dictation": {"stt": {"provider": "openai", "apiKey": "sk-dictation", "baseUrl": base}}}}),
            None,
        )
        .await?;
    assert_eq!(s["features"]["dictation"]["stt"]["hasApiKey"], true, "{s}");
    assert!(s["features"]["dictation"]["stt"].get("apiKey").is_none());
    assert_eq!(s["features"]["voiceMode"]["stt"]["provider"], "local");
    assert_eq!(dictate(&client, pcm, &clip).await?, "hello world");
    // Ogg goes to the same endpoint as it is.
    assert_eq!(
        dictate(&client, "audio/ogg", b"OggS-clip").await?,
        "hello world"
    );
    let hits = paseo_core::lock(&openai_hits).clone();
    assert_eq!(hits.len(), 2);
    for h in &hits {
        assert_eq!(h.path, "/v1/audio/transcriptions");
        assert_eq!(
            h.headers.get("authorization").and_then(|v| v.to_str().ok()),
            Some("Bearer sk-dictation")
        );
    }
    assert!(String::from_utf8_lossy(&hits[1].body).contains("OggS-clip"));
    assert!(paseo_core::lock(&groq_hits).is_empty());

    // Off: no capability, readiness says so, and clips are refused.
    client
        .call(
            "speech.settings.patch",
            json!({"patch": {"dictation": {"enabled": false}}}),
            None,
        )
        .await?;
    let r = client.call("speech.readiness", json!({}), None).await?;
    assert_eq!(r["dictation"]["reasonCode"], "disabled", "{r}");
    assert_eq!(r["dictation"]["enabled"], false);
    assert!(!ctx.capabilities().await.iter().any(|c| c == "dictation"));
    let e = dictate(&client, pcm, &clip)
        .await
        .err()
        .map(|e| e.to_string());
    assert!(e.is_some_and(|e| e.contains("Dictation is off")));
    Ok(())
}

/// Dictation on the built-in `local` engine needs its model: it is required, downloads in the
/// background, cannot be deleted, and a clip before it is installed says so.
#[tokio::test]
async fn local_dictation_requires_its_model() -> anyhow::Result<()> {
    let (archives, _open) = archive_server().await?;
    let (_dir, _ctx, client) = local_host(&archives).await?;
    const STT: &str = "parakeet-tdt-0.6b-v2-int8";
    client
        .call(
            "speech.settings.patch",
            json!({"patch": {"dictation": {"stt": {"provider": "local"}}}}),
            None,
        )
        .await?;
    let r = client.call("speech.readiness", json!({}), None).await?;
    assert_eq!(r["requiredLocalModelIds"], json!([STT]), "{r}");
    assert_eq!(r["missingLocalModelIds"], json!([STT]));
    assert_eq!(r["download"]["inProgress"], true);
    assert_eq!(r["realtimeVoice"]["reasonCode"], "disabled");
    let e = client
        .call("speech.local_models.delete", json!({"modelId": STT}), None)
        .await
        .err()
        .map(|e| e.message);
    assert_eq!(
        e.as_deref(),
        Some(
            "parakeet-tdt-0.6b-v2-int8 is selected for dictation or voice mode. Choose another model first."
        )
    );
    let e = dictate(&client, "audio/pcm;rate=16000;bits=16", &tone(300, 0.3))
        .await
        .err()
        .map(|e| e.to_string())
        .unwrap_or_default();
    assert!(e.contains(STT), "{e}");
    // Model ids are checked against the catalog.
    let e = client
        .call(
            "speech.settings.patch",
            json!({"patch": {"dictation": {"stt": {"model": "nope"}}}}),
            None,
        )
        .await
        .err()
        .map(|e| e.message);
    assert_eq!(
        e.as_deref(),
        Some("Unknown local speech-to-text model: nope")
    );
    Ok(())
}

/// An OpenAI audio mock whose transcriptions answer `texts` in order, each after its delay.
async fn transcripts_mock(texts: Vec<(u64, &'static str)>) -> anyhow::Result<String> {
    let texts = Arc::new(Mutex::new(std::collections::VecDeque::from(texts)));
    let app = axum::Router::new().fallback(move |uri: Uri| {
        let texts = texts.clone();
        async move {
            if !uri.path().ends_with("/audio/transcriptions") {
                return TTS_BYTES.to_vec();
            }
            let next = paseo_core::lock(&texts).pop_front();
            let (delay, text) = next.unwrap_or((0, ""));
            tokio::time::sleep(Duration::from_millis(delay)).await;
            json!({"text": text}).to_string().into_bytes()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok(format!("http://{addr}/v1"))
}

struct Talk {
    _dir: tempfile::TempDir,
    ctx: Ctx,
    session: Value,
    agent: Agent,
    client: Arc<Client>,
    channel: u16,
    rx: mpsc::UnboundedReceiver<CallEvent>,
}

/// A voice session with the fake agent, transcribing with [`transcripts_mock`].
async fn talk(agent: FakeAgent, texts: Vec<(u64, &'static str)>) -> anyhow::Result<Talk> {
    let base = transcripts_mock(texts).await?;
    let agent: Agent = Arc::new(Mutex::new(agent));
    let (dir, ctx) = daemon(agent.clone()).await?;
    let (_, token) = ctx.auth.issue_client("test").await?;
    let client = Arc::new(Client::connect(&serve(&ctx).await?, &token).await?);
    enable_voice(&client, &base).await?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let c = client.clone();
    tokio::spawn(async move {
        c.call_with_events("voice.start", json!({"agent": AGENT}), None, tx)
            .await
    });
    let started = next_event(&mut rx, "started").await?;
    let channel = started["channel"]
        .as_u64()
        .and_then(|c| u16::try_from(c).ok())
        .ok_or_else(|| anyhow::anyhow!("no channel"))?;
    Ok(Talk {
        _dir: dir,
        ctx,
        session: started["session"].clone(),
        agent,
        client,
        channel,
        rx,
    })
}

/// Quiet, speech, then silence long enough to end the turn.
fn spoken() -> Vec<u8> {
    let mut audio = tone(500, 0.0005);
    audio.extend(tone(1500, 0.3));
    audio.extend(tone(1500, 0.0005));
    audio
}

/// TS sends spoken input with `activeTurnBehavior: "interrupt"`: it does not wait behind a
/// running turn.
#[tokio::test]
async fn spoken_input_interrupts_a_running_turn() -> anyhow::Result<()> {
    let agent = FakeAgent {
        status: "idle".into(),
        turn_running: true,
        ..FakeAgent::default()
    };
    let mut t = talk(agent, vec![(0, "do it now")]).await?;
    upload(&t.client, t.channel, &spoken()).await?;
    assert_eq!(
        next_event(&mut t.rx, "transcription_result").await?["text"],
        "do it now"
    );
    for _ in 0..100 {
        if !paseo_core::lock(&t.agent).promotes.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(
        paseo_core::lock(&t.agent).promotes,
        vec![json!({"id": AGENT, "prompt": "p1", "behavior": "interrupt"})]
    );
    Ok(())
}

/// TS drops an utterance whose transcript is still out when the user speaks again: only the
/// latest reaches the agent.
#[tokio::test]
async fn speaking_again_drops_the_unfinished_transcript() -> anyhow::Result<()> {
    let agent = FakeAgent {
        status: "idle".into(),
        ..FakeAgent::default()
    };
    let mut t = talk(agent, vec![(1500, "first"), (0, "second")]).await?;
    upload(&t.client, t.channel, &spoken()).await?;
    next_event(&mut t.rx, "activity_log").await?;
    // The first transcript is still out (1.5s) when the user speaks again.
    tokio::time::sleep(Duration::from_millis(300)).await;
    upload(&t.client, t.channel, &spoken()).await?;
    let heard = next_event(&mut t.rx, "transcription_result").await?;
    assert_eq!(heard["text"], "second");
    tokio::time::sleep(Duration::from_millis(1800)).await;
    let prompts = paseo_core::lock(&t.agent).prompts.clone();
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    assert!(prompts[0].contains("second"), "{prompts:?}");
    while let Ok(e) = t.rx.try_recv() {
        assert_ne!(e.event, "transcription_result", "{:?}", e.data);
    }
    Ok(())
}

impl Talk {
    /// The agent's `voice.speak`, running in the background.
    fn speak(&self, text: &str) -> tokio::task::JoinHandle<Result<Value, ApiError>> {
        let (ctx, text) = (self.ctx.clone(), text.to_string());
        tokio::spawn(async move {
            ctx.call(&agent_caller(), None, "voice.speak", json!({"text": text}))
                .await
        })
    }

    /// Quiet, then speech long enough for the detector to hear the user start talking.
    async fn start_talking(&mut self) -> anyhow::Result<()> {
        let mut audio = tone(500, 0.0005);
        audio.extend(tone(1500, 0.3));
        upload(&self.client, self.channel, &audio).await?;
        assert_eq!(
            next_event(&mut self.rx, "voice_input_state").await?,
            json!({"isSpeaking": true})
        );
        Ok(())
    }

    /// No `audio_output` arrives within `ms`.
    async fn assert_silent_for(&mut self, ms: u64) {
        let heard =
            next_event_within(&mut self.rx, "audio_output", Duration::from_millis(ms)).await;
        assert!(heard.is_err(), "audio played: {heard:?}");
    }
}

/// TS `plays a speak call made after a turn that ended with an empty transcript`: barge-in
/// cancels only the playback in flight, so a turn with no words does not mute later speech.
#[tokio::test]
async fn speak_plays_after_a_turn_with_an_empty_transcript() -> anyhow::Result<()> {
    let agent = FakeAgent {
        status: "idle".into(),
        ..FakeAgent::default()
    };
    let mut t = talk(agent, vec![(0, "")]).await?;
    upload(&t.client, t.channel, &spoken()).await?;
    assert_eq!(
        next_event(&mut t.rx, "transcription_result").await?["text"],
        ""
    );
    let speak = t.speak("A worker report.");
    next_event(&mut t.rx, "audio_output").await?;
    assert!(!speak.is_finished(), "speak waits for playback");
    Ok(())
}

/// TS `holds a speak call that arrives while the user is talking until the turn ends`.
#[tokio::test]
async fn speak_during_the_users_turn_plays_when_it_ends() -> anyhow::Result<()> {
    let agent = FakeAgent {
        status: "idle".into(),
        ..FakeAgent::default()
    };
    let mut t = talk(agent, vec![(0, "what did the worker find")]).await?;
    t.start_talking().await?;
    let speak = t.speak("A worker report.");
    t.assert_silent_for(500).await;
    assert!(
        !speak.is_finished(),
        "speak waits for the user's turn to end"
    );
    upload(&t.client, t.channel, &tone(1500, 0.0005)).await?;
    assert_eq!(
        next_event(&mut t.rx, "transcription_result").await?["text"],
        "what did the worker find"
    );
    next_event(&mut t.rx, "audio_output").await?;
    assert!(!speak.is_finished(), "speak waits for playback");
    Ok(())
}

/// TS `drops a held speak call when voice mode is turned off during the user's turn`.
#[tokio::test]
async fn a_held_speak_is_dropped_when_voice_mode_stops() -> anyhow::Result<()> {
    let agent = FakeAgent {
        status: "idle".into(),
        ..FakeAgent::default()
    };
    let mut t = talk(agent, vec![(0, "never sent")]).await?;
    t.start_talking().await?;
    let speak = t.speak("A late report.");
    t.assert_silent_for(300).await;
    assert!(!speak.is_finished(), "speak must still be held");
    t.client
        .call("voice.stop", json!({"session": t.session}), None)
        .await?;
    let r = tokio::time::timeout(Duration::from_secs(5), speak).await???;
    assert_eq!(r, json!({"ok": true}));
    t.assert_silent_for(300).await;
    Ok(())
}

/// Cancelling the caller drops its future, even while the user's turn is still open.
#[tokio::test]
async fn a_held_speak_is_cancelled_by_its_caller() -> anyhow::Result<()> {
    let agent = FakeAgent {
        status: "idle".into(),
        ..FakeAgent::default()
    };
    let mut t = talk(agent, vec![(0, "done")]).await?;
    t.start_talking().await?;
    let speak = t.speak("A cancelled report.");
    t.assert_silent_for(300).await;
    speak.abort();
    assert!(matches!(speak.await, Err(e) if e.is_cancelled()));
    upload(&t.client, t.channel, &tone(1500, 0.0005)).await?;
    next_event(&mut t.rx, "transcription_result").await?;
    t.assert_silent_for(300).await;
    Ok(())
}
