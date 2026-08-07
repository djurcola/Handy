use crate::actions;
use crate::cli::CliArgs;
use crate::managers::transcription::TranscriptionManager;
use crate::settings::get_settings;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::io::Cursor;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;
use tauri::{AppHandle, Manager};
use tokio::sync::Mutex;

const DEFAULT_MAX_WAV_MIB: usize = 100;
const MAX_CONFIGURABLE_WAV_MIB: usize = 1024;

#[derive(Clone)]
struct ServerState {
    app: AppHandle,
    transcription: Arc<TranscriptionManager>,
    model: String,
    token: Option<Arc<str>>,
    device_index: Option<usize>,
    max_wav_bytes: usize,
    inference: Arc<Mutex<()>>,
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    model: String,
    loaded: bool,
    bound_backend: Option<String>,
}

#[derive(Deserialize, Default)]
struct TranscribeQuery {
    post_process: Option<bool>,
}

#[derive(Serialize)]
struct TranscribeResponse {
    model: String,
    raw_text: String,
    text: String,
    post_processed: bool,
    audio_secs: f64,
    transcribe_ms: u64,
    post_process_ms: u64,
    total_ms: u64,
    rtf: f64,
}

#[derive(Debug)]
struct ApiError(StatusCode, String);

impl ApiError {
    fn bad_request(message: impl Into<String>) -> Self {
        Self(StatusCode::BAD_REQUEST, message.into())
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (self.0, Json(json!({ "error": self.1 }))).into_response()
    }
}

pub(crate) fn run(app: &AppHandle, args: &CliArgs, addr: SocketAddr) -> i32 {
    let token = std::env::var("HANDY_SERVER_TOKEN")
        .ok()
        .filter(|value| !value.is_empty());
    if !addr.ip().is_loopback() && token.is_none() {
        eprintln!("error: refusing non-loopback server bind without HANDY_SERVER_TOKEN");
        return 2;
    }
    let max_wav_bytes = match max_wav_bytes_from_env() {
        Ok(value) => value,
        Err(error) => {
            eprintln!("error: {}", error);
            return 2;
        }
    };

    let settings = get_settings(app);
    let model = args
        .model
        .clone()
        .unwrap_or_else(|| settings.selected_model.clone());
    if model.is_empty() {
        eprintln!("error: no model selected (pass --model or pick one in the app)");
        return 2;
    }

    let transcription = Arc::clone(&app.state::<Arc<TranscriptionManager>>());
    let load_started = Instant::now();
    if let Err(error) = transcription.load_model_with_device(&model, args.device_index) {
        eprintln!("error: load_model('{}') failed: {}", model, error);
        return 1;
    }
    log::info!(
        "Transcription server model '{}' loaded in {}ms",
        model,
        load_started.elapsed().as_millis()
    );

    let state = ServerState {
        app: app.clone(),
        transcription,
        model,
        token: token.map(Arc::from),
        device_index: args.device_index,
        max_wav_bytes,
        inference: Arc::new(Mutex::new(())),
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("error: failed to start HTTP runtime: {}", error);
            return 1;
        }
    };

    runtime.block_on(async move {
        let listener = match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => listener,
            Err(error) => {
                eprintln!("error: failed to bind {}: {}", addr, error);
                return 1;
            }
        };
        let router = Router::new()
            .route("/health", get(health))
            .route("/v1/transcribe", post(transcribe))
            .layer(DefaultBodyLimit::max(max_wav_bytes))
            .route_layer(middleware::from_fn_with_state(state.clone(), authenticate))
            .with_state(state);

        log::info!("Transcription server listening on http://{}", addr);
        match axum::serve(listener, router)
            .with_graceful_shutdown(shutdown_signal())
            .await
        {
            Ok(()) => 0,
            Err(error) => {
                eprintln!("error: HTTP server failed: {}", error);
                1
            }
        }
    })
}

async fn health(State(state): State<ServerState>) -> Result<Json<HealthResponse>, ApiError> {
    Ok(Json(HealthResponse {
        status: "ok",
        model: state.model,
        loaded: state.transcription.is_model_loaded(),
        bound_backend: state.transcription.current_backend(),
    }))
}

async fn transcribe(
    State(state): State<ServerState>,
    Query(query): Query<TranscribeQuery>,
    headers: HeaderMap,
    body: Bytes,
) -> Result<Json<TranscribeResponse>, ApiError> {
    let total_started = Instant::now();
    validate_content_type(&headers)?;
    if body.len() > state.max_wav_bytes {
        return Err(ApiError(
            StatusCode::PAYLOAD_TOO_LARGE,
            format!("request body exceeds {} bytes", state.max_wav_bytes),
        ));
    }
    let samples = decode_wav(&body)?;
    let audio_secs = samples.len() as f64 / 16_000.0;
    let settings = get_settings(&state.app);
    let should_post_process = query.post_process.unwrap_or(settings.post_process_enabled);

    let (raw_text, transcribe_ms) = {
        let _inference = state.inference.lock().await;
        if !state.transcription.is_model_loaded() {
            state
                .transcription
                .load_model_with_device(&state.model, state.device_index)
                .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
        }
        let transcribe_started = Instant::now();
        let raw_text = state
            .transcription
            .transcribe(samples)
            .map_err(|error| ApiError(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
        (raw_text, elapsed_ms(transcribe_started))
    };

    let post_process_started = Instant::now();
    let text = if should_post_process {
        actions::post_process_transcription(&settings, &raw_text)
            .await
            .ok_or_else(|| {
                ApiError(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "post-processing failed; check the configured provider, model, credentials, and prompt"
                        .to_string(),
                )
            })?
    } else {
        raw_text.clone()
    };
    let post_process_ms = if should_post_process {
        elapsed_ms(post_process_started)
    } else {
        0
    };
    let rtf = if transcribe_ms == 0 {
        0.0
    } else {
        audio_secs / (transcribe_ms as f64 / 1000.0)
    };

    Ok(Json(TranscribeResponse {
        model: state.model,
        raw_text,
        text,
        post_processed: should_post_process,
        audio_secs,
        transcribe_ms,
        post_process_ms,
        total_ms: elapsed_ms(total_started),
        rtf,
    }))
}

async fn authenticate(
    State(state): State<ServerState>,
    request: axum::http::Request<Body>,
    next: Next,
) -> Result<Response, ApiError> {
    authorize(request.headers(), state.token.as_deref())?;
    Ok(next.run(request).await)
}

fn authorize(headers: &HeaderMap, token: Option<&str>) -> Result<(), ApiError> {
    let Some(token) = token else {
        return Ok(());
    };
    let authorized = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|provided| constant_time_eq(provided.as_bytes(), token.as_bytes()));
    if authorized {
        Ok(())
    } else {
        Err(ApiError(
            StatusCode::UNAUTHORIZED,
            "missing or invalid bearer token".to_string(),
        ))
    }
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    let mut difference = left.len() ^ right.len();
    for index in 0..left.len().max(right.len()) {
        difference |= left.get(index).copied().unwrap_or(0) as usize
            ^ right.get(index).copied().unwrap_or(0) as usize;
    }
    difference == 0
}

fn validate_content_type(headers: &HeaderMap) -> Result<(), ApiError> {
    let valid = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(str::trim)
        .is_some_and(|value| value == "audio/wav" || value == "application/octet-stream");
    if valid {
        Ok(())
    } else {
        Err(ApiError(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "Content-Type must be audio/wav or application/octet-stream".to_string(),
        ))
    }
}

fn decode_wav(bytes: &[u8]) -> Result<Vec<f32>, ApiError> {
    let mut reader = hound::WavReader::new(Cursor::new(bytes))
        .map_err(|error| ApiError::bad_request(format!("invalid WAV: {}", error)))?;
    let spec = reader.spec();
    if spec.sample_rate != 16_000
        || spec.channels != 1
        || spec.bits_per_sample != 16
        || spec.sample_format != hound::SampleFormat::Int
    {
        return Err(ApiError::bad_request(format!(
            "expected 16 kHz mono 16-bit PCM WAV, got {} Hz / {} ch / {}-bit {:?}",
            spec.sample_rate, spec.channels, spec.bits_per_sample, spec.sample_format
        )));
    }
    reader
        .samples::<i16>()
        .map(|sample| {
            sample
                .map(|value| value as f32 / i16::MAX as f32)
                .map_err(|error| ApiError::bad_request(format!("invalid WAV samples: {}", error)))
        })
        .collect()
}

fn elapsed_ms(started: Instant) -> u64 {
    started.elapsed().as_millis() as u64
}

fn max_wav_bytes_from_env() -> Result<usize, String> {
    let mib = match std::env::var("HANDY_SERVER_MAX_BODY_MIB") {
        Ok(value) => value.parse::<usize>().map_err(|_| {
            "HANDY_SERVER_MAX_BODY_MIB must be an integer between 1 and 1024".to_string()
        })?,
        Err(std::env::VarError::NotPresent) => DEFAULT_MAX_WAV_MIB,
        Err(std::env::VarError::NotUnicode(_)) => {
            return Err("HANDY_SERVER_MAX_BODY_MIB is not valid Unicode".to_string())
        }
    };
    if !(1..=MAX_CONFIGURABLE_WAV_MIB).contains(&mib) {
        return Err("HANDY_SERVER_MAX_BODY_MIB must be between 1 and 1024".to_string());
    }
    Ok(mib * 1024 * 1024)
}

async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut terminate = signal(SignalKind::terminate()).expect("install SIGTERM handler");
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
    log::info!("Transcription server shutting down");
}

#[cfg(test)]
mod tests {
    use super::{authorize, decode_wav, validate_content_type};
    use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
    use std::io::Cursor;

    fn wav(spec: hound::WavSpec) -> Vec<u8> {
        let mut output = Cursor::new(Vec::new());
        {
            let mut writer = hound::WavWriter::new(&mut output, spec).unwrap();
            for _ in 0..spec.channels {
                writer.write_sample(123_i16).unwrap();
            }
            writer.finalize().unwrap();
        }
        output.into_inner()
    }

    #[test]
    fn bearer_auth_is_required_only_when_configured() {
        let mut headers = HeaderMap::new();
        assert!(authorize(&headers, None).is_ok());
        assert_eq!(
            authorize(&headers, Some("secret")).unwrap_err().0,
            StatusCode::UNAUTHORIZED
        );
        headers.insert(
            header::AUTHORIZATION,
            HeaderValue::from_static("Bearer secret"),
        );
        assert!(authorize(&headers, Some("secret")).is_ok());
        assert_eq!(
            authorize(&headers, Some("other")).unwrap_err().0,
            StatusCode::UNAUTHORIZED
        );
    }

    #[test]
    fn content_type_accepts_only_supported_audio_types() {
        let mut headers = HeaderMap::new();
        for value in [
            "audio/wav",
            "audio/wav; charset=binary",
            "application/octet-stream",
        ] {
            headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(value));
            assert!(validate_content_type(&headers).is_ok());
        }
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("audio/mpeg"));
        assert_eq!(
            validate_content_type(&headers).unwrap_err().0,
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
    }

    #[test]
    fn wav_validation_accepts_required_format() {
        let bytes = wav(hound::WavSpec {
            channels: 1,
            sample_rate: 16_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        });
        assert_eq!(decode_wav(&bytes).unwrap().len(), 1);
    }

    #[test]
    fn wav_validation_rejects_wrong_format_and_invalid_data() {
        let bytes = wav(hound::WavSpec {
            channels: 2,
            sample_rate: 44_100,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        });
        assert_eq!(decode_wav(&bytes).unwrap_err().0, StatusCode::BAD_REQUEST);
        assert_eq!(
            decode_wav(b"not a wav").unwrap_err().0,
            StatusCode::BAD_REQUEST
        );
    }
}
