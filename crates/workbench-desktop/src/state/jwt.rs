//! JWT inspection, editing, signing, unsigned `none` encoding, and local
//! candidate-secret verification against a wordlist file.
//!
//! Decoding never selects a verification algorithm. Keys are held in memory
//! only and are never written to disk.

use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use gpui_kit::{App, Task};
use serde_json::Value;
use workbench_core::tools::jwt::{self, Key};
pub(super) use workbench_core::tools::jwt::{Algorithm, Times};

use super::AppState;

const MAX_CANDIDATE_BYTES: usize = 4096;

pub(super) struct Inspection {
    pub header: String,
    pub payload: String,
    pub times: Times,
    pub unsigned: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct WordlistStatus {
    pub(crate) tested: usize,
    pub(crate) running: bool,
    pub(crate) cancelled: bool,
    pub(crate) matched: Option<String>,
    pub(crate) error: Option<String>,
}

#[derive(Clone)]
pub(super) struct WordlistControl {
    cancel: Arc<AtomicBool>,
    state: Arc<Mutex<WordlistStatus>>,
}

impl WordlistControl {
    pub(super) fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub(super) fn snapshot(&self) -> WordlistStatus {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

pub(super) fn is_symmetric(algorithm: Algorithm) -> bool {
    matches!(
        algorithm,
        Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512
    )
}

impl AppState {
    pub(super) fn inspect_token(&self, source: &str) -> Result<Inspection, jwt::Error> {
        let token = jwt::parse(source.trim())?;
        Ok(Inspection {
            header: token.pretty_header()?,
            payload: token.pretty_payload()?,
            times: token.times(),
            unsigned: token.is_unsigned(),
        })
    }

    pub(super) fn verify_signature(
        &self,
        source: &str,
        algorithm: Algorithm,
        key: &str,
    ) -> Result<(), jwt::Error> {
        if key.is_empty() {
            return Err(jwt::Error::Key);
        }
        let key = if is_symmetric(algorithm) {
            Key::Secret(key.as_bytes())
        } else {
            Key::Pem(key)
        };
        jwt::parse(source.trim())?.verify(algorithm, key)
    }

    /// Re-signs edited header and payload JSON with `algorithm` and `key`.
    pub(super) fn sign_token(
        &self,
        source: &str,
        header_json: &str,
        payload_json: &str,
        algorithm: Algorithm,
        key: &str,
    ) -> Result<String, jwt::Error> {
        if key.is_empty() {
            return Err(jwt::Error::Key);
        }
        let mut token = jwt::parse(source.trim()).or_else(|_| jwt::parse("e30.e30."))?;
        token.edit_header(header_json)?;
        token.edit_payload(payload_json)?;
        let key = if is_symmetric(algorithm) {
            Key::Secret(key.as_bytes())
        } else {
            Key::Pem(key)
        };
        token.sign(algorithm, key)
    }

    /// Encodes an unsigned compact JWT (`alg: "none"`, empty signature segment).
    pub(super) fn build_unsigned_token(
        &self,
        header_json: &str,
        payload_json: &str,
    ) -> Result<String, jwt::Error> {
        let mut header: Value =
            serde_json::from_str(header_json).map_err(|e| jwt::Error::Json(e.to_string()))?;
        let Some(header_obj) = header.as_object_mut() else {
            return Err(jwt::Error::Object);
        };
        if header_obj.contains_key("crit") || header_obj.get("b64").is_some_and(|v| v != true) {
            return Err(jwt::Error::Unsupported);
        }
        header_obj.insert("alg".into(), Value::String("none".into()));

        let payload: Value =
            serde_json::from_str(payload_json).map_err(|e| jwt::Error::Json(e.to_string()))?;
        if !payload.is_object() {
            return Err(jwt::Error::Object);
        }

        let header_bytes =
            serde_json::to_vec(&header).map_err(|e| jwt::Error::Json(e.to_string()))?;
        let payload_bytes =
            serde_json::to_vec(&payload).map_err(|e| jwt::Error::Json(e.to_string()))?;
        let compact = format!(
            "{}.{}.",
            URL_SAFE_NO_PAD.encode(header_bytes),
            URL_SAFE_NO_PAD.encode(payload_bytes)
        );
        if compact.len() > jwt::MAX_BYTES {
            return Err(jwt::Error::Limit);
        }
        // Validate round-trip through the core parser.
        jwt::parse(&compact)?;
        Ok(compact)
    }

    /// Checks an HS-signed JWT against candidate secrets in a wordlist file
    /// (one per line) on the background executor. Returns a handle to cancel
    /// and read progress, plus the background task.
    pub(super) fn test_hs_wordlist(
        &self,
        source: String,
        algorithm: Algorithm,
        path: PathBuf,
        cx: &App,
    ) -> Result<(WordlistControl, Task<WordlistStatus>), String> {
        if !is_symmetric(algorithm) {
            return Err("Wordlist secret testing applies only to HS256, HS384, or HS512.".into());
        }
        let token = jwt::parse(source.trim()).map_err(|e| e.to_string())?;
        if token.is_unsigned() {
            return Err("Unsigned tokens have no HMAC signature to test.".into());
        }
        let header_alg = token.header.get("alg").and_then(Value::as_str);
        if header_alg != Some(algorithm.name()) {
            return Err(format!(
                "Selected algorithm {} does not match token header alg ({}).",
                algorithm.name(),
                header_alg.unwrap_or("missing")
            ));
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let state = Arc::new(Mutex::new(WordlistStatus {
            tested: 0,
            running: true,
            cancelled: false,
            matched: None,
            error: None,
        }));
        let control = WordlistControl {
            cancel: cancel.clone(),
            state: state.clone(),
        };

        let task = cx.background_executor().spawn(async move {
            let result = run_wordlist(&token, algorithm, &path, &cancel, &state);
            let mut guard = state.lock().unwrap_or_else(|e| e.into_inner());
            *guard = result.clone();
            result
        });
        Ok((control, task))
    }
}

fn run_wordlist(
    token: &jwt::Token,
    algorithm: Algorithm,
    path: &PathBuf,
    cancel: &AtomicBool,
    shared: &Mutex<WordlistStatus>,
) -> WordlistStatus {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(err) => {
            return WordlistStatus {
                tested: 0,
                running: false,
                cancelled: false,
                matched: None,
                error: Some(format!("Could not open wordlist: {err}")),
            };
        }
    };
    let mut reader = BufReader::new(file);
    let mut line = String::new();
    let mut tested = 0usize;

    loop {
        if cancel.load(Ordering::Relaxed) {
            return WordlistStatus {
                tested,
                running: false,
                cancelled: true,
                matched: None,
                error: None,
            };
        }
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(err) => {
                return WordlistStatus {
                    tested,
                    running: false,
                    cancelled: false,
                    matched: None,
                    error: Some(format!("Error reading wordlist: {err}")),
                };
            }
        }
        let candidate = line.trim_end_matches(['\r', '\n']);
        if candidate.is_empty() || candidate.len() > MAX_CANDIDATE_BYTES {
            continue;
        }
        tested += 1;
        if token
            .verify(algorithm, Key::Secret(candidate.as_bytes()))
            .is_ok()
        {
            return WordlistStatus {
                tested,
                running: false,
                cancelled: false,
                matched: Some(candidate.to_string()),
                error: None,
            };
        }
        if tested.is_multiple_of(64) {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.tested = tested;
        }
    }

    WordlistStatus {
        tested,
        running: false,
        cancelled: false,
        matched: None,
        error: None,
    }
}
