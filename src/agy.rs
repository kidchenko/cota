//! agy — Google's Antigravity CLI — and its model quota.
//!
//! agy signs in with a Google account and keeps the OAuth token where
//! go-keyring puts it: on Windows, a generic credential named
//! `gemini:antigravity` in Credential Manager. The token is a Go
//! `oauth2.Token` as JSON — `access_token`, `refresh_token`, `expiry`.
//!
//! The quota comes from `fetchAvailableModels`, the call agy itself makes every
//! few minutes. Like Anthropic's usage endpoint it is **undocumented**, and it
//! answers 403 to any caller that does not name itself as Antigravity, hence
//! `agyUserAgent` in the config. The response lists every model with a
//! `quotaInfo { remainingFraction, resetTime }`; models from one provider
//! share a pool, so they are folded into one limit per provider, at the
//! fullest member.
//!
//! The same rule as for Claude applies: we do **not** refresh the token. agy
//! refreshes it hourly while it runs; when it has lapsed we say so and wait,
//! rather than spend agy's refresh token from a second process.
//!
//! We tried the polite route first. agy's local language server has the same
//! quota behind a CSRF token, but that token only reaches the agent's own
//! shell commands — not hooks, and the CLI does not run sidecars — so there is
//! nothing outside agy that can ask it.

use crate::config::Config;
use crate::timefmt;
use crate::usage::{Limit, Severity, Source};
use serde::Deserialize;
use std::collections::BTreeMap;
use traykit::ldebug;

const MODELS_URL: &str =
    "https://daily-cloudcode-pa.googleapis.com/v1internal:fetchAvailableModels";

#[derive(Debug)]
pub enum AgyError {
    /// The token's `expiry` has passed. agy renews it while it runs.
    Expired,
    Unauthorized,
    RateLimited,
    Http(u16),
    Transport(String),
    Unreadable(String),
    Malformed(String),
}

impl std::fmt::Display for AgyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Expired => write!(f, "sign-in expired \u{2014} open agy to renew it"),
            Self::Unauthorized => write!(f, "token rejected \u{2014} open agy to renew it"),
            Self::RateLimited => write!(f, "rate limited"),
            Self::Http(c) => write!(f, "endpoint returned HTTP {c}"),
            Self::Transport(_) => write!(f, "No network connection"),
            Self::Unreadable(_) => write!(f, "credentials unreadable"),
            Self::Malformed(_) => write!(f, "unexpected response"),
        }
    }
}

impl AgyError {
    /// For the log, which wants the underlying error the panel leaves out.
    pub fn detail(&self) -> String {
        match self {
            Self::Transport(e) => format!("network: {e}"),
            Self::Unreadable(e) => format!("credentials unreadable: {e}"),
            Self::Malformed(e) => format!("unexpected response: {e}"),
            other => other.to_string(),
        }
    }
}

// ---------------------------------------------------------------------------
// Wire shapes. Every field optional; unknown fields ignored.
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct StoredCredential {
    token: Option<StoredToken>,
}

#[derive(Deserialize)]
struct StoredToken {
    access_token: Option<String>,
    expiry: Option<String>,
}

#[derive(Deserialize)]
struct RawModels {
    models: Option<BTreeMap<String, RawModel>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawModel {
    model_provider: Option<String>,
    quota_info: Option<RawQuota>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawQuota {
    remaining_fraction: Option<f64>,
    reset_time: Option<String>,
}

// ---------------------------------------------------------------------------
// Fetch
// ---------------------------------------------------------------------------

/// `None` when agy is switched off or not signed in on this machine — not an
/// error, just a source that is not there.
pub fn fetch(cfg: &Config) -> Option<Result<Vec<Limit>, AgyError>> {
    if !cfg.agy {
        return None;
    }
    let text = match stored_credential() {
        Ok(Some(t)) => t,
        Ok(None) => return None,
        Err(e) => return Some(Err(AgyError::Unreadable(e))),
    };
    Some(fetch_with(cfg, &text))
}

fn fetch_with(cfg: &Config, credential: &str) -> Result<Vec<Limit>, AgyError> {
    let stored: StoredCredential =
        serde_json::from_str(credential).map_err(|e| AgyError::Unreadable(e.to_string()))?;
    let token = stored
        .token
        .ok_or_else(|| AgyError::Unreadable("no token".into()))?;
    let access = token
        .access_token
        .filter(|t| !t.is_empty())
        .ok_or_else(|| AgyError::Unreadable("no access_token".into()))?;

    // Unlike Claude's, an expired Google token is certain to be refused, so
    // asking anyway would only spend a request on a 401.
    let expiry = token.expiry.as_deref().and_then(timefmt::parse_rfc3339);
    if expiry.is_some_and(|e| e <= crate::util::now_unix()) {
        return Err(AgyError::Expired);
    }

    let url = std::env::var("COTA_AGY_URL").unwrap_or_else(|_| MODELS_URL.into());
    let response = crate::usage::http_agent()
        .post(&url)
        .header("Authorization", &format!("Bearer {access}"))
        .header("User-Agent", &cfg.agy_user_agent)
        .header("Content-Type", "application/json")
        .send("{}");

    let mut response = match response {
        Ok(r) => r,
        Err(ureq::Error::StatusCode(401)) | Err(ureq::Error::StatusCode(403)) => {
            return Err(AgyError::Unauthorized)
        }
        Err(ureq::Error::StatusCode(429)) => return Err(AgyError::RateLimited),
        Err(ureq::Error::StatusCode(c)) => return Err(AgyError::Http(c)),
        Err(e) => return Err(AgyError::Transport(e.to_string())),
    };
    let body = response
        .body_mut()
        // The model list is ~60 KB, past ureq's default read limit's comfort.
        .with_config()
        .limit(4 * 1024 * 1024)
        .read_to_string()
        .map_err(|e| AgyError::Transport(e.to_string()))?;

    // Model ids and quota only; no prompts or account data in this response.
    ldebug!("agy models response: {} bytes", body.len());
    parse(&body)
}

pub fn parse(body: &str) -> Result<Vec<Limit>, AgyError> {
    let raw: RawModels =
        serde_json::from_str(body).map_err(|e| AgyError::Malformed(e.to_string()))?;

    // One pool per provider. The fullest member speaks for the pool: if any
    // model in it is running low, that is the wall.
    let mut pools: BTreeMap<String, (f64, Option<u64>)> = BTreeMap::new();
    for model in raw.models.unwrap_or_default().into_values() {
        let Some(q) = model.quota_info else { continue };
        let Some(remaining) = q.remaining_fraction else {
            continue;
        };
        let used = ((1.0 - remaining) * 100.0).clamp(0.0, 100.0);
        let resets = q.reset_time.as_deref().and_then(timefmt::parse_rfc3339);
        let label = label_for(model.model_provider.as_deref().unwrap_or(""));
        let pool = pools.entry(label).or_insert((used, resets));
        if used > pool.0 || (pool.1.is_none() && resets.is_some() && used >= pool.0) {
            *pool = (used, resets.or(pool.1));
        }
    }

    if pools.is_empty() {
        return Err(AgyError::Malformed("no model carried quotaInfo".into()));
    }

    Ok(pools
        .into_iter()
        .map(|(label, (percent, resets_at))| Limit {
            label,
            percent,
            severity: Severity::effective(None, percent),
            resets_at,
            is_active: false,
            source: Source::Agy,
        })
        .collect())
}

/// `MODEL_PROVIDER_GOOGLE` → "agy Gemini"; every other provider → "agy Other
/// models".
///
/// agy also sells Claude (and other vendors') models from a second pool, and
/// naming that pool "Claude" put a row reading "Claude 0%" inside agy's card —
/// right under Claude Code's, where it read as Claude Code's own limit. So
/// agy's own models get their name and everything else is "Other models";
/// several vendors there collapse into one row at the fullest, which is the
/// number that matters. The "agy " prefix keeps toasts and state keys apart
/// from Claude Code's; the panel strips it inside agy's card.
fn label_for(provider: &str) -> String {
    match provider {
        "MODEL_PROVIDER_GOOGLE" => "agy Gemini".into(),
        _ => "agy Other models".into(),
    }
}

// ---------------------------------------------------------------------------
// Where the credential lives
// ---------------------------------------------------------------------------

/// `Ok(None)` when there is no agy sign-in on this machine.
#[cfg(windows)]
fn stored_credential() -> Result<Option<String>, String> {
    use windows::core::w;
    use windows::Win32::Security::Credentials::{
        CredFree, CredReadW, CREDENTIALW, CRED_TYPE_GENERIC,
    };

    let mut cred: *mut CREDENTIALW = std::ptr::null_mut();
    // SAFETY: CredReadW fills `cred` on success; it is read once and released
    // with CredFree, the only deallocator it may be given to.
    unsafe {
        if CredReadW(w!("gemini:antigravity"), CRED_TYPE_GENERIC, None, &mut cred).is_err() {
            return Ok(None);
        }
        let c = &*cred;
        let bytes =
            std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize).to_vec();
        CredFree(cred as *const _);
        String::from_utf8(bytes)
            .map(Some)
            .map_err(|e| e.to_string())
    }
}

/// agy's keyring on macOS and Linux has not been looked at yet, so there it
/// counts as not signed in rather than guessing at a service name.
#[cfg(not(windows))]
fn stored_credential() -> Result<Option<String>, String> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Trimmed from a real response.
    const SAMPLE: &str = r#"{
      "models": {
        "gemini-3-flash": {"displayName": "Gemini 3 Flash", "modelProvider": "MODEL_PROVIDER_GOOGLE",
          "quotaInfo": {"remainingFraction": 0.9657104, "resetTime": "2026-12-08T12:42:10Z"}},
        "gemini-4-hydrogen-sonar": {"modelProvider": "MODEL_PROVIDER_GOOGLE",
          "quotaInfo": {"remainingFraction": 0.9657104, "resetTime": "2026-12-08T12:42:10Z"}},
        "tab_flash_lite_preview": {"modelProvider": "MODEL_PROVIDER_GOOGLE",
          "quotaInfo": {"remainingFraction": 1}},
        "claude-opus-5-5-high": {"modelProvider": "MODEL_PROVIDER_ANTHROPIC",
          "quotaInfo": {"remainingFraction": 1, "resetTime": "2026-12-08T13:33:45Z"}},
        "claude-sonnet-5-5-low": {"modelProvider": "MODEL_PROVIDER_ANTHROPIC",
          "quotaInfo": {"remainingFraction": 0.4, "resetTime": "2026-12-08T13:33:45Z"}}
      },
      "defaultAgentModelId": "claude-opus-5-5-low"
    }"#;

    #[test]
    fn one_limit_per_provider_at_its_fullest_model() {
        let limits = parse(SAMPLE).unwrap();
        assert_eq!(limits.len(), 2);
        let gemini = limits.iter().find(|l| l.label == "agy Gemini").unwrap();
        assert!((gemini.percent - 3.43).abs() < 0.01, "{}", gemini.percent);
        assert_eq!(
            gemini.resets_at,
            timefmt::parse_rfc3339("2026-12-08T12:42:10Z")
        );
        let claude = limits
            .iter()
            .find(|l| l.label == "agy Other models")
            .unwrap();
        assert!((claude.percent - 60.0).abs() < 0.01);
    }

    #[test]
    fn a_model_without_a_reset_does_not_blank_its_pools_reset() {
        // The tab-completion models report a full allowance with no window.
        let limits = parse(SAMPLE).unwrap();
        let gemini = limits.iter().find(|l| l.label == "agy Gemini").unwrap();
        assert!(gemini.resets_at.is_some());
    }

    #[test]
    fn nothing_usable_is_an_error() {
        assert!(matches!(
            parse(r#"{"models": {}}"#),
            Err(AgyError::Malformed(_))
        ));
        assert!(matches!(parse("nope"), Err(AgyError::Malformed(_))));
    }

    #[test]
    fn an_expired_token_is_not_sent() {
        let cred = r#"{"token":{"access_token":"x","expiry":"2001-01-01T00:00:00Z"}}"#;
        assert!(matches!(
            fetch_with(&Config::default(), cred),
            Err(AgyError::Expired)
        ));
    }

    #[test]
    fn only_gemini_is_named_and_the_rest_is_other_models() {
        assert_eq!(label_for("MODEL_PROVIDER_ANTHROPIC"), "agy Other models");
        assert_eq!(label_for("MODEL_PROVIDER_MISTRAL"), "agy Other models");
    }
}
