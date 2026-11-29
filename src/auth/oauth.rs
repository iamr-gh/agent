//! Codex token exchange, refresh, and device authorization.
use super::now_ms;
use crate::engine::check_interrupt;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use llm_api::Result;
use serde_json::{Value, json};
use std::io::{self, Write};
use std::time::{Duration, Instant};
use ureq::{Agent, Body, http::Response};

pub(super) const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub(super) const ISSUER: &str = "https://auth.openai.com";
const DEVICE: &str = "https://auth.openai.com/codex/device";
const CALLBACK: &str = "https://auth.openai.com/deviceauth/callback";

pub(super) struct OAuth<'a> {
    agent: Agent,
    issuer: &'a str,
}

impl<'a> OAuth<'a> {
    pub(super) fn new(issuer: &'a str) -> Self {
        Self {
            agent: Agent::config_builder()
                .timeout_global(Some(Duration::from_secs(15)))
                .max_redirects(0)
                .http_status_as_error(false)
                .build()
                .into(),
            issuer,
        }
    }

    fn post(&self, path: &str, data: Value) -> Result<Response<Body>> {
        Ok(self
            .agent
            .post(format!("{}{path}", self.issuer))
            .header("Content-Type", "application/json")
            .send(data.to_string())
            .map_err(|_| "could not reach the Codex authorization server")?)
    }

    fn device_login(&self, announce: impl FnOnce(&str) -> Result<()>) -> Result<Value> {
        check_interrupt()?;
        let mut reply = self.post(
            "/api/accounts/deviceauth/usercode",
            json!({"client_id": CLIENT_ID}),
        )?;
        if matches!(reply.status().as_u16(), 403 | 404) {
            return Err("device login unavailable; enable device code authorization in your ChatGPT security settings (or ask your workspace admin)".into());
        }
        let device = response(&mut reply)?;
        let id = field(&device, "device_auth_id")?;
        let code = device["user_code"]
            .as_str()
            .or_else(|| device["usercode"].as_str())
            .filter(|s| {
                !s.is_empty()
                    && s.len() <= 64
                    && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            })
            .ok_or("invalid Codex device user code")?;
        let interval = device["interval"]
            .as_u64()
            .or_else(|| {
                device["interval"]
                    .as_str()
                    .and_then(|s| s.trim().parse().ok())
            })
            .unwrap_or(5)
            .max(1);
        announce(code)?;
        let deadline = Instant::now() + Duration::from_secs(15 * 60);
        let mut interval = Duration::from_secs(interval);
        loop {
            check_interrupt()?;
            if Instant::now() >= deadline {
                return Err("Codex device login timed out".into());
            }
            let mut reply = self.post(
                "/api/accounts/deviceauth/token",
                json!({"device_auth_id": id, "user_code": code}),
            )?;
            match reply.status().as_u16() {
                403 | 404 => {} // Upstream signals authorization pending with either status.
                429 => interval = interval.saturating_add(Duration::from_secs(5)),
                _ => {
                    let grant = response(&mut reply)?;
                    return self.exchange(
                        CALLBACK,
                        field(&grant, "authorization_code")?,
                        field(&grant, "code_verifier")?,
                    );
                }
            }
            let wake =
                Instant::now() + interval.min(deadline.saturating_duration_since(Instant::now()));
            loop {
                check_interrupt()?;
                let remaining = wake.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break;
                }
                std::thread::sleep(remaining.min(Duration::from_millis(100)));
            }
        }
    }

    pub(super) fn exchange(&self, redirect: &str, code: &str, verifier: &str) -> Result<Value> {
        check_interrupt()?;
        let mut reply = self
            .agent
            .post(format!("{}/oauth/token", self.issuer))
            .send_form([
                ("grant_type", "authorization_code"),
                ("client_id", CLIENT_ID),
                ("redirect_uri", redirect),
                ("code", code),
                ("code_verifier", verifier),
            ])
            .map_err(|_| "could not exchange the Codex authorization code")?;
        profile(response(&mut reply)?, None)
    }

    fn refresh(&self, token: &str) -> Result<Value> {
        let mut reply = self.post(
            "/oauth/token",
            json!({
                "client_id": CLIENT_ID, "grant_type": "refresh_token", "refresh_token": token,
            }),
        )?;
        profile(response(&mut reply)?, Some(token))
    }
}

pub(super) fn device_login() -> Result<Value> {
    OAuth::new(ISSUER).device_login(|code| {
        let mut out = io::stdout().lock();
        writeln!(
            out,
            "Open {DEVICE} in your browser and sign in with ChatGPT."
        )?;
        writeln!(out, "Enter this one-time code: {code}")?;
        writeln!(
            out,
            "Keep the code private. Waiting for approval (Ctrl-C to cancel)…"
        )?;
        out.flush()?;
        Ok(())
    })
}

pub(super) fn refresh(token: &str) -> Result<Value> {
    OAuth::new(ISSUER).refresh(token)
}

fn response(reply: &mut Response<Body>) -> Result<Value> {
    if !reply.status().is_success() {
        return Err(format!(
            "Codex authorization returned HTTP {}",
            reply.status().as_u16()
        )
        .into());
    }
    let bytes = reply
        .body_mut()
        .with_config()
        .limit(super::LIMIT)
        .read_to_vec()
        .map_err(|_| "could not read Codex authorization response")?;
    Ok(serde_json::from_slice(&bytes).map_err(|_| "invalid Codex authorization response")?)
}

fn field<'a>(data: &'a Value, name: &str) -> Result<&'a str> {
    data[name]
        .as_str()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("Codex authorization response missing {name}").into())
}

// These claims only supply metadata for the access token received over TLS.
// Authorization and signature validation are the responsibility of the Codex backend.
fn claims(jwt: &str) -> Result<Value> {
    let payload = jwt.split('.').nth(1).ok_or("invalid Codex JWT")?;
    let bytes = URL_SAFE_NO_PAD
        .decode(payload)
        .map_err(|_| "invalid Codex JWT encoding")?;
    Ok(serde_json::from_slice(&bytes).map_err(|_| "invalid Codex JWT claims")?)
}

fn profile(tokens: Value, previous_refresh: Option<&str>) -> Result<Value> {
    const AUTH_CLAIM: &str = "https://api.openai.com/auth";
    let access = field(&tokens, "access_token")?;
    let access_claims = claims(access)?;
    let id_claims = tokens["id_token"].as_str().map(claims).transpose()?;
    let account = access_claims[AUTH_CLAIM]["chatgpt_account_id"]
        .as_str()
        .or_else(|| id_claims.as_ref()?[AUTH_CLAIM]["chatgpt_account_id"].as_str())
        .ok_or("missing ChatGPT account in Codex token claims")?;
    let expires = access_claims["exp"]
        .as_u64()
        .and_then(|s| s.checked_mul(1000))
        .or_else(|| {
            tokens["expires_in"]
                .as_u64()?
                .checked_mul(1000)?
                .checked_add(now_ms().ok()?)
        })
        .ok_or("missing Codex access token expiry")?;
    let refresh = tokens["refresh_token"]
        .as_str()
        .filter(|s| !s.is_empty())
        .or(previous_refresh)
        .ok_or("missing Codex refresh token")?;
    Ok(
        json!({"version": 1, "access_token": access, "account_id": account, "expires_at_ms": expires,
        "refresh_token": refresh}),
    )
}

#[cfg(test)]
#[path = "../../tests/unit/oauth.rs"]
mod tests;
