//! Speech to text, behind one seam.
//!
//! [`Transcriber`] takes a WAV and an API key and gives back text or a typed
//! failure. [`Groq`] and [`ElevenLabs`] are adapters behind it, so choosing a
//! provider costs no changes to the session, and every adapter is tested
//! against a local server instead of the network.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use reqwest::blocking::multipart::{Form, Part};
use serde::{Deserialize, Serialize};

use crate::{audio::MarkedReader, config::ProviderId};

/// What the user asked us to send.
pub struct Request<'a> {
    pub wav: &'a [u8],
    pub api_key: &'a str,
    /// ISO-639-1 hint; providers auto-detect when this is `None`.
    pub language: Option<&'a str>,
    /// Optional vocabulary/spelling hint passed to Whisper's `prompt` field.
    pub prompt: Option<&'a str>,
    /// Set to the moment the request body is fully written, so the caller can
    /// separate upload time from provider time.
    pub uploaded: &'a Arc<Mutex<Option<Instant>>>,
}

/// Formats dictionary terms as a Whisper `prompt` hint, or `None` when empty.
pub fn dictionary_prompt(dictionary: &[String]) -> Option<String> {
    let terms: Vec<&str> = dictionary
        .iter()
        .map(|term| term.trim())
        .filter(|term| !term.is_empty())
        .collect();
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(", "))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transcript {
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GroqModel {
    pub id: String,
    pub active: bool,
    pub context_window: u64,
}

#[derive(Debug, Deserialize)]
struct ModelsReply {
    data: Vec<ModelReply>,
}

#[derive(Debug, Deserialize)]
struct ModelReply {
    id: String,
    #[serde(default = "model_active")]
    active: bool,
    #[serde(default)]
    context_window: u64,
}

fn model_active() -> bool {
    true
}

pub fn groq_models(key: &str) -> Result<Vec<GroqModel>, TranscribeError> {
    let client = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .map_err(|error| TranscribeError::Request {
            detail: format!("could not create the Groq model request: {error}"),
        })?;
    let response = client
        .get("https://api.groq.com/openai/v1/models")
        .bearer_auth(key)
        .send()
        .map_err(|source| TranscribeError::Network { source })?;
    let status = response.status();
    if !status.is_success() {
        let message = response
            .text()
            .map_err(|source| TranscribeError::Network { source })?;
        return Err(TranscribeError::Unavailable {
            status: status.as_u16(),
            message,
        });
    }
    let body = response
        .text()
        .map_err(|source| TranscribeError::Network { source })?;
    let reply: ModelsReply =
        serde_json::from_str(&body).map_err(|error| TranscribeError::Malformed {
            detail: format!("could not read Groq's model list: {error}"),
        })?;
    let mut models: Vec<_> = reply
        .data
        .into_iter()
        .filter(|model| model.active)
        .map(|model| GroqModel {
            id: model.id,
            active: model.active,
            context_window: model.context_window,
        })
        .collect();
    models.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(models)
}

#[derive(Debug, thiserror::Error)]
pub enum TranscribeError {
    #[error("no API key is stored for this provider; add one in Settings")]
    MissingKey,
    #[error("the provider rejected the API key")]
    Rejected,
    #[error("the provider is rate limiting this key; try again in a moment")]
    RateLimited,
    #[error("the provider failed with status {status}: {message}")]
    Unavailable { status: u16, message: String },
    #[error("the provider could not be reached: {source}")]
    Network {
        #[source]
        source: reqwest::Error,
    },
    #[error("the provider's reply was not readable: {detail}")]
    Malformed { detail: String },
    #[error("the request could not be built: {detail}")]
    Request { detail: String },
}

pub trait Transcriber {
    fn transcribe(&self, request: &Request<'_>) -> Result<Transcript, TranscribeError>;
}

/// The adapter for a configured provider. Callers choose a provider; only this
/// seam knows an endpoint, an auth header and a request shape.
pub fn transcriber_for(provider: ProviderId, groq_model: &str) -> Box<dyn Transcriber> {
    match provider {
        ProviderId::Groq => Box::new(Groq::new(groq_model)),
        ProviderId::ElevenLabs => Box::new(ElevenLabs::new()),
    }
}

/// The model each adapter uses, for History rows written before a reply exists.
pub fn model_for(provider: ProviderId, groq_model: &str) -> String {
    match provider {
        ProviderId::Groq if groq_model.is_empty() => crate::config::DEFAULT_GROQ_MODEL.to_owned(),
        ProviderId::Groq => groq_model.to_owned(),
        ProviderId::ElevenLabs => ElevenLabs::DEFAULT_MODEL.to_owned(),
    }
}

/// Tests a key by making a real request with a short silent WAV. The provider
/// accepts or rejects the key on the same path a dictation uses; no microphone
/// and no words are involved.
pub fn key_test(transcriber: &dyn Transcriber, key: &str) -> Result<Transcript, TranscribeError> {
    let wav = short_silence()?;
    let uploaded = Arc::new(Mutex::new(None));
    transcriber.transcribe(&Request {
        wav: &wav,
        api_key: key,
        language: Some("en"),
        prompt: None,
        uploaded: &uploaded,
    })
}

/// One second of silence, encoded the same way a real recording is.
fn short_silence() -> Result<Vec<u8>, TranscribeError> {
    use std::io::Cursor;

    let spec = hound::WavSpec {
        channels: 1,
        sample_rate: crate::audio::TARGET_SAMPLE_RATE,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut out = Cursor::new(Vec::new());
    let mut writer = hound::WavWriter::new(&mut out, spec).map_err(|error| TranscribeError::Request {
        detail: format!("could not build the key test's WAV: {error}"),
    })?;
    for _ in 0..crate::audio::TARGET_SAMPLE_RATE {
        writer
            .write_sample(0i16)
            .map_err(|error| TranscribeError::Request {
                detail: format!("could not write the key test's WAV: {error}"),
            })?;
    }
    writer
        .finalize()
        .map_err(|error| TranscribeError::Request {
            detail: format!("could not finish the key test's WAV: {error}"),
        })?;
    Ok(out.into_inner())
}

/// Groq's OpenAI-compatible transcription endpoint.
#[derive(Debug, Clone)]
pub struct Groq {
    endpoint: String,
    model: String,
}

impl Groq {
    pub const DEFAULT_ENDPOINT: &'static str =
        "https://api.groq.com/openai/v1/audio/transcriptions";

    pub fn new(model: impl Into<String>) -> Self {
        Self {
            endpoint: Self::DEFAULT_ENDPOINT.to_owned(),
            model: model.into(),
        }
    }

    /// Points the adapter somewhere else. Tests use this; nothing else should.
    #[cfg(test)]
    pub fn at(endpoint: impl Into<String>, model: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            model: model.into(),
        }
    }

    fn form(&self, request: &Request<'_>) -> Result<Form, TranscribeError> {
        let part = Part::reader_with_length(
            MarkedReader::new(request.wav.to_vec(), Arc::clone(request.uploaded)),
            request.wav.len() as u64,
        )
        .file_name("speech.wav")
        .mime_str("audio/wav")
        .map_err(|error| TranscribeError::Request {
            detail: error.to_string(),
        })?;

        let mut form = Form::new()
            .text("model", self.model.clone())
            .text("response_format", "json")
            .text("temperature", "0")
            .part("file", part);

        if let Some(language) = request.language {
            form = form.text("language", language.to_owned());
        }
        if let Some(prompt) = request.prompt {
            form = form.text("prompt", prompt.to_owned());
        }

        Ok(form)
    }
}

impl Default for Groq {
    fn default() -> Self {
        Self::new("")
    }
}

#[derive(serde::Deserialize)]
struct GroqReply {
    text: String,
}

impl Transcriber for Groq {
    fn transcribe(&self, request: &Request<'_>) -> Result<Transcript, TranscribeError> {
        if request.api_key.trim().is_empty() {
            return Err(TranscribeError::MissingKey);
        }

        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|error| TranscribeError::Request {
                detail: error.to_string(),
            })?;

        let response = client
            .post(&self.endpoint)
            .bearer_auth(request.api_key)
            .multipart(self.form(request)?)
            .send()
            .map_err(|source| TranscribeError::Network { source })?;

        let status = response.status().as_u16();
        let body = response
            .text()
            .map_err(|source| TranscribeError::Network { source })?;

        match status {
            200..=299 => {
                let reply: GroqReply =
                    serde_json::from_str(&body).map_err(|error| TranscribeError::Malformed {
                        detail: format!("{error}; body was {}", summarize(&body)),
                    })?;
                Ok(Transcript {
                    text: reply.text.trim().to_owned(),
                })
            }
            401 | 403 => Err(TranscribeError::Rejected),
            429 => Err(TranscribeError::RateLimited),
            other => Err(TranscribeError::Unavailable {
                status: other,
                message: summarize(&body),
            }),
        }
    }
}

/// ElevenLabs' Scribe transcription endpoint.
#[derive(Debug, Clone)]
pub struct ElevenLabs {
    endpoint: String,
    model: String,
}

impl ElevenLabs {
    pub const DEFAULT_ENDPOINT: &'static str = "https://api.elevenlabs.io/v1/speech-to-text";
    pub const DEFAULT_MODEL: &'static str = "scribe_v3";

    pub fn new() -> Self {
        Self {
            endpoint: Self::DEFAULT_ENDPOINT.to_owned(),
            model: Self::DEFAULT_MODEL.to_owned(),
        }
    }

    /// Points the adapter somewhere else. Tests use this; nothing else should.
    #[cfg(test)]
    pub fn at(endpoint: impl Into<String>) -> Self {
        Self {
            endpoint: endpoint.into(),
            model: Self::DEFAULT_MODEL.to_owned(),
        }
    }

    fn form(&self, request: &Request<'_>) -> Result<Form, TranscribeError> {
        let part = Part::reader_with_length(
            MarkedReader::new(request.wav.to_vec(), Arc::clone(request.uploaded)),
            request.wav.len() as u64,
        )
        .file_name("speech.wav")
        .mime_str("audio/wav")
        .map_err(|error| TranscribeError::Request {
            detail: error.to_string(),
        })?;

        let mut form = Form::new()
            .text("model_id", self.model.clone())
            .part("file", part);

        if let Some(language) = request.language {
            form = form.text("language_code", language.to_owned());
        }
        // Scribe has no Whisper-style prompt field. Dictionary terms reach
        // Cleanup after transcription, not the provider.
        Ok(form)
    }
}

impl Default for ElevenLabs {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(serde::Deserialize)]
struct ElevenLabsReply {
    text: String,
}

impl Transcriber for ElevenLabs {
    fn transcribe(&self, request: &Request<'_>) -> Result<Transcript, TranscribeError> {
        if request.api_key.trim().is_empty() {
            return Err(TranscribeError::MissingKey);
        }

        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|error| TranscribeError::Request {
                detail: error.to_string(),
            })?;

        let response = client
            .post(&self.endpoint)
            .header("xi-api-key", request.api_key)
            .multipart(self.form(request)?)
            .send()
            .map_err(|source| TranscribeError::Network { source })?;

        let status = response.status().as_u16();
        let body = response
            .text()
            .map_err(|source| TranscribeError::Network { source })?;

        match status {
            200..=299 => {
                let reply: ElevenLabsReply =
                    serde_json::from_str(&body).map_err(|error| TranscribeError::Malformed {
                        detail: format!("{error}; body was {}", summarize(&body)),
                    })?;
                Ok(Transcript {
                    text: reply.text.trim().to_owned(),
                })
            }
            401 | 403 => Err(TranscribeError::Rejected),
            429 => Err(TranscribeError::RateLimited),
            other => Err(TranscribeError::Unavailable {
                status: other,
                message: summarize(&body),
            }),
        }
    }
}

fn summarize(body: &str) -> String {
    let collapsed = body.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > 300 {
        let cut: String = collapsed.chars().take(300).collect();
        format!("{cut}…")
    } else {
        collapsed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    struct Captured {
        path: String,
        authorization: Option<String>,
        api_key: Option<String>,
        content_type: Option<String>,
        body: Vec<u8>,
    }

    /// Groq's endpoint, for the tests that only care about Groq.
    fn mock(
        status: u16,
        reply: &'static str,
    ) -> (String, mpsc::Receiver<Captured>, std::thread::JoinHandle<()>) {
        mock_at("/openai/v1/audio/transcriptions", status, reply)
    }

    /// Serves exactly one request at `path`, then answers with `status` and `body`.
    fn mock_at(
        path: &'static str,
        status: u16,
        reply: &'static str,
    ) -> (String, mpsc::Receiver<Captured>, std::thread::JoinHandle<()>) {
        let server = tiny_http::Server::http("127.0.0.1:0").expect("bind mock server");
        let port = server
            .server_addr()
            .to_ip()
            .expect("mock server listens on ip")
            .port();
        let (tx, rx) = mpsc::channel();

        let handle = std::thread::spawn(move || {
            let mut request = server.recv().expect("the mock server gets a request");

            let mut body = Vec::new();
            request
                .as_reader()
                .read_to_end(&mut body)
                .expect("read the mock request body");

            let headers: Vec<(String, String)> = request
                .headers()
                .iter()
                .map(|h| (h.field.as_str().as_str().to_lowercase(), h.value.as_str().to_owned()))
                .collect();
            let header = |name: &str| {
                headers
                    .iter()
                    .find(|(field, _)| field == name)
                    .map(|(_, value)| value.clone())
            };

            tx.send(Captured {
                path: request.url().to_owned(),
                authorization: header("authorization"),
                api_key: header("xi-api-key"),
                content_type: header("content-type"),
                body,
            })
            .expect("the caller is still waiting for the captured request");

            let response = tiny_http::Response::from_string(reply).with_status_code(status);
            request.respond(response).expect("answer the mock request");
        });

        (
            format!("http://127.0.0.1:{port}{path}"),
            rx,
            handle,
        )
    }

    fn ask(endpoint: &str, key: &str) -> Result<Transcript, TranscribeError> {
        let wav = b"RIFFmock".to_vec();
        let uploaded = Arc::new(Mutex::new(None));
        Groq::at(endpoint, "whisper-model").transcribe(&Request {
            wav: &wav,
            api_key: key,
            language: Some("en"),
            prompt: None,
            uploaded: &uploaded,
        })
    }

    #[test]
    fn the_request_looks_like_groq_expects_and_the_text_comes_back() {
        let (endpoint, captured, handle) = mock(200, r#"{"text":"  hello there  "}"#);

        let transcript = ask(&endpoint, "gsk-test").expect("transcribe");
        let request = captured.recv().expect("the adapter made a request");
        handle.join().expect("mock thread");

        assert_eq!(transcript.text, "hello there");
        assert_eq!(request.path, "/openai/v1/audio/transcriptions");
        assert_eq!(request.authorization.as_deref(), Some("Bearer gsk-test"));
        assert!(request
            .content_type
            .as_deref()
            .is_some_and(|value| value.starts_with("multipart/form-data")));

        let body = String::from_utf8_lossy(&request.body);
        assert!(body.contains("name=\"model\""));
        assert!(body.contains("whisper-model"));
        assert!(body.contains("name=\"file\"; filename=\"speech.wav\""));
        assert!(body.contains("name=\"language\""));
        assert!(body.contains("RIFFmock"), "the audio bytes are the part's body");
    }

    #[test]
    fn a_rejected_key_is_its_own_failure() {
        let (endpoint, _captured, _handle) = mock(401, r#"{"error":"bad key"}"#);
        assert!(matches!(
            ask(&endpoint, "gsk-wrong"),
            Err(TranscribeError::Rejected)
        ));
    }

    #[test]
    fn rate_limiting_is_its_own_failure() {
        let (endpoint, _captured, _handle) = mock(429, "slow down");
        assert!(matches!(
            ask(&endpoint, "gsk-test"),
            Err(TranscribeError::RateLimited)
        ));
    }

    #[test]
    fn a_server_error_keeps_the_status_and_the_body() {
        let (endpoint, _captured, _handle) = mock(503, "upstream unavailable");
        match ask(&endpoint, "gsk-test") {
            Err(TranscribeError::Unavailable { status, message }) => {
                assert_eq!(status, 503);
                assert!(message.contains("upstream unavailable"));
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    #[test]
    fn an_unreachable_provider_is_a_network_failure() {
        let result = ask("http://127.0.0.1:1/openai/v1/audio/transcriptions", "gsk-test");
        assert!(matches!(result, Err(TranscribeError::Network { .. })));
    }

    #[test]
    fn a_reply_that_is_not_json_is_malformed_not_empty_text() {
        let (endpoint, _captured, _handle) = mock(200, "<html>gateway</html>");
        assert!(matches!(
            ask(&endpoint, "gsk-test"),
            Err(TranscribeError::Malformed { .. })
        ));
    }

    #[test]
    fn a_missing_key_is_refused_before_any_request() {
        let uploaded = Arc::new(Mutex::new(None));
        let wav = b"RIFFmock".to_vec();
        let result = Groq::at("http://127.0.0.1:1/never", "whisper-model").transcribe(&Request {
            wav: &wav,
            api_key: "   ",
            language: None,
            prompt: None,
            uploaded: &uploaded,
        });
        assert!(matches!(result, Err(TranscribeError::MissingKey)));
    }

    #[test]
    fn dictionary_prompt_is_forwarded_to_whisper_when_present() {
        let (endpoint, captured, handle) = mock(200, r#"{"text":"Sotto on Wayland"}"#);
        let wav = b"RIFFmock".to_vec();
        let uploaded = Arc::new(Mutex::new(None));
        let prompt = dictionary_prompt(&["Sotto".to_owned(), " ".to_owned(), "Wayland".to_owned()]);
        assert_eq!(prompt.as_deref(), Some("Sotto, Wayland"));

        Groq::at(&endpoint, "whisper-model")
            .transcribe(&Request {
                wav: &wav,
                api_key: "gsk-test",
                language: None,
                prompt: prompt.as_deref(),
                uploaded: &uploaded,
            })
            .expect("transcribe");
        let request = captured.recv().expect("request");
        handle.join().expect("mock thread");

        let body = String::from_utf8_lossy(&request.body);
        assert!(body.contains("name=\"prompt\""));
        assert!(body.contains("Sotto, Wayland"));
    }

    fn ask_eleven(endpoint: &str, key: &str) -> Result<Transcript, TranscribeError> {
        let wav = b"RIFFmock".to_vec();
        let uploaded = Arc::new(Mutex::new(None));
        ElevenLabs::at(endpoint).transcribe(&Request {
            wav: &wav,
            api_key: key,
            language: Some("en"),
            prompt: None,
            uploaded: &uploaded,
        })
    }

    #[test]
    fn elevenlabs_request_looks_like_scribe_expects_and_the_text_comes_back() {
        let (endpoint, captured, handle) =
            mock_at("/v1/speech-to-text", 200, r#"{"text":"  hello there  "}"#);

        let transcript = ask_eleven(&endpoint, "xi-test").expect("transcribe");
        let request = captured.recv().expect("the adapter made a request");
        handle.join().expect("mock thread");

        assert_eq!(transcript.text, "hello there");
        assert_eq!(request.path, "/v1/speech-to-text");
        assert_eq!(request.api_key.as_deref(), Some("xi-test"));
        assert!(request.authorization.is_none(), "Scribe uses xi-api-key, not Bearer");
        assert!(request
            .content_type
            .as_deref()
            .is_some_and(|value| value.starts_with("multipart/form-data")));

        let body = String::from_utf8_lossy(&request.body);
        assert!(body.contains("name=\"model_id\""));
        assert!(body.contains(ElevenLabs::DEFAULT_MODEL));
        assert!(body.contains("name=\"file\"; filename=\"speech.wav\""));
        assert!(body.contains("name=\"language_code\""));
        assert!(body.contains("RIFFmock"), "the audio bytes are the part's body");
    }

    #[test]
    fn elevenlabs_rejected_key_is_its_own_failure() {
        let (endpoint, _captured, handle) =
            mock_at("/v1/speech-to-text", 401, r#"{"detail":"invalid api key"}"#);
        let result = ask_eleven(&endpoint, "xi-wrong");
        handle.join().expect("mock thread");

        assert!(matches!(result, Err(TranscribeError::Rejected)));
    }

    #[test]
    fn elevenlabs_rate_limiting_is_its_own_failure() {
        let (endpoint, _captured, handle) =
            mock_at("/v1/speech-to-text", 429, r#"{"detail":"slow down"}"#);
        let result = ask_eleven(&endpoint, "xi-test");
        handle.join().expect("mock thread");

        assert!(matches!(result, Err(TranscribeError::RateLimited)));
    }

    #[test]
    fn elevenlabs_server_error_keeps_the_status_and_the_body() {
        let (endpoint, _captured, handle) = mock_at(
            "/v1/speech-to-text",
            503,
            r#"{"detail":"upstream unavailable"}"#,
        );
        let result = ask_eleven(&endpoint, "xi-test");
        handle.join().expect("mock thread");

        match result {
            Err(TranscribeError::Unavailable { status, message }) => {
                assert_eq!(status, 503);
                assert!(message.contains("upstream unavailable"));
            }
            other => panic!("expected Unavailable, got {other:?}"),
        }
    }

    #[test]
    fn elevenlabs_unreachable_provider_is_a_network_failure() {
        let result = ask_eleven("http://127.0.0.1:1/v1/speech-to-text", "xi-test");
        assert!(matches!(result, Err(TranscribeError::Network { .. })));
    }

    #[test]
    fn elevenlabs_reply_that_is_not_json_is_malformed_not_empty_text() {
        let (endpoint, _captured, handle) =
            mock_at("/v1/speech-to-text", 200, "<html>gateway</html>");
        let result = ask_eleven(&endpoint, "xi-test");
        handle.join().expect("mock thread");

        assert!(matches!(result, Err(TranscribeError::Malformed { .. })));
    }

    #[test]
    fn elevenlabs_missing_key_is_refused_before_any_request() {
        let uploaded = Arc::new(Mutex::new(None));
        let wav = b"RIFFmock".to_vec();
        let result = ElevenLabs::at("http://127.0.0.1:1/never").transcribe(&Request {
            wav: &wav,
            api_key: "   ",
            language: None,
            prompt: None,
            uploaded: &uploaded,
        });
        assert!(matches!(result, Err(TranscribeError::MissingKey)));
    }

    /// The wizard's test and the Speech section's test run through this seam.
    fn adapter_at(provider: ProviderId, endpoint: &str) -> Box<dyn Transcriber> {
        match provider {
            ProviderId::Groq => Box::new(Groq::at(endpoint, "whisper-model")),
            ProviderId::ElevenLabs => Box::new(ElevenLabs::at(endpoint)),
        }
    }

    #[test]
    fn a_key_test_sends_a_real_wav_for_either_provider() {
        for provider in [ProviderId::Groq, ProviderId::ElevenLabs] {
            let path = match provider {
                ProviderId::Groq => "/openai/v1/audio/transcriptions",
                ProviderId::ElevenLabs => "/v1/speech-to-text",
            };
            let (endpoint, captured, handle) = mock_at(path, 200, r#"{"text":""}"#);
            let adapter = adapter_at(provider, &endpoint);

            key_test(adapter.as_ref(), "test-key").expect("key test");
            let request = captured.recv().expect("a request");
            handle.join().expect("mock thread");

            assert_eq!(request.path, path);
            let body = String::from_utf8_lossy(&request.body);
            assert!(body.contains("name=\"file\""), "a real WAV part is uploaded");
            assert!(body.contains("RIFF"), "the WAV header is in the part");
        }
    }

    #[test]
    fn a_rejected_key_fails_the_key_test_for_either_provider() {
        for provider in [ProviderId::Groq, ProviderId::ElevenLabs] {
            let (endpoint, _captured, handle) = mock_at("/key-test", 401, r#"{"error":"bad key"}"#);
            let adapter = adapter_at(provider, &endpoint);

            let result = key_test(adapter.as_ref(), "wrong-key");
            handle.join().expect("mock thread");

            assert!(matches!(result, Err(TranscribeError::Rejected)));
        }
    }

    #[test]
    fn each_provider_names_the_model_its_adapter_uses() {
        assert_eq!(
            model_for(ProviderId::Groq, ""),
            crate::config::DEFAULT_GROQ_MODEL
        );
        assert_eq!(
            model_for(ProviderId::ElevenLabs, ""),
            ElevenLabs::DEFAULT_MODEL
        );
    }
}
