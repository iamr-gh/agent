//! Browser sign-in via the Codex CLI's registered loopback redirect and PKCE.
use super::oauth::{CLIENT_ID, ISSUER, OAuth};
use crate::engine::check_interrupt;
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use llm_api::Result;
use percent_encoding::{NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use ring::{digest, rand};
use serde_json::Value;
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const CALLBACK: &str = "/auth/callback";
const PORTS: [u16; 2] = [1455, 1457];

pub(super) fn login() -> Result<Value> {
    check_interrupt()?;
    let listener = PORTS
        .into_iter()
        .find_map(|port| TcpListener::bind((Ipv4Addr::LOCALHOST, port)).ok())
        .ok_or("could not listen on localhost ports 1455 or 1457; free one or use `ag login --device-auth`")?;
    browser_login(&OAuth::new(ISSUER), ISSUER, listener, |url, port| {
        {
            let mut out = io::stdout().lock();
            writeln!(out, "Open this link in your browser to sign in:\n{url}")?;
            writeln!(out, "Waiting on localhost:{port} (Ctrl-C to cancel)…")?;
            out.flush()?;
        }
        open_browser(url);
        Ok(())
    })
}

fn open_browser(url: &str) {
    if std::env::var_os("SSH_CONNECTION").is_some() {
        return;
    }
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    // Best effort: the printed link also works without an opener or GUI.
    if let Ok(mut child) = Command::new(opener)
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    {
        std::thread::spawn(move || {
            let _ = child.wait();
        });
    }
}

fn secret() -> Result<String> {
    let rng = rand::SystemRandom::new();
    let bytes =
        rand::generate::<[u8; 32]>(&rng).map_err(|_| "could not generate OAuth randomness")?;
    Ok(URL_SAFE_NO_PAD.encode(bytes.expose()))
}

fn challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(digest::digest(&digest::SHA256, verifier.as_bytes()))
}

fn authorize_url(issuer: &str, redirect: &str, challenge: &str, state: &str) -> String {
    let query = [
        ("response_type", "code"),
        ("client_id", CLIENT_ID),
        ("redirect_uri", redirect),
        ("scope", "openid profile email offline_access"),
        ("code_challenge", challenge),
        ("code_challenge_method", "S256"),
        ("state", state),
        ("id_token_add_organizations", "true"),
        ("codex_cli_simplified_flow", "true"),
        ("originator", "codex_cli_rs"),
    ]
    .map(|(key, value)| format!("{key}={}", utf8_percent_encode(value, NON_ALPHANUMERIC)))
    .join("&");
    format!("{issuer}/oauth/authorize?{query}")
}

fn browser_login(
    oauth: &OAuth<'_>,
    issuer: &str,
    listener: TcpListener,
    announce: impl FnOnce(&str, u16) -> Result<()>,
) -> Result<Value> {
    listener.set_nonblocking(true)?;
    let address = listener.local_addr()?;
    let host = address.to_string();
    let redirect = format!("http://{host}{CALLBACK}");
    let verifier = secret()?;
    let state = secret()?;
    announce(
        &authorize_url(issuer, &redirect, &challenge(&verifier), &state),
        address.port(),
    )?;
    let deadline = Instant::now() + Duration::from_secs(15 * 60);
    loop {
        check_interrupt()?;
        if Instant::now() >= deadline {
            return Err("Codex browser sign-in timed out".into());
        }
        let mut stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e.into()),
        };
        match read_callback(&mut stream, &host, &state) {
            Callback::Ignore => reply(
                &mut stream,
                "400 Bad Request",
                "Not a valid sign-in callback.",
            ),
            Callback::Denied => {
                reply(
                    &mut stream,
                    "400 Bad Request",
                    "Sign-in was not approved. Return to your terminal.",
                );
                return Err("Codex browser sign-in was not approved".into());
            }
            Callback::Code(code) => {
                let result = oauth.exchange(&redirect, &code, &verifier);
                if result.is_ok() {
                    reply(
                        &mut stream,
                        "200 OK",
                        "Browser sign-in complete. Return to your terminal.",
                    );
                } else {
                    reply(
                        &mut stream,
                        "400 Bad Request",
                        "Sign-in could not be completed. Return to your terminal.",
                    );
                }
                return result;
            }
        }
    }
}

fn reply(stream: &mut TcpStream, status: &str, message: &str) {
    let _ = stream.set_write_timeout(Some(Duration::from_secs(1)));
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{message}",
        message.len()
    );
}

#[derive(Debug, PartialEq, Eq)]
enum Callback {
    Ignore,
    Denied,
    Code(String),
}

fn read_callback(stream: &mut TcpStream, host: &str, state: &str) -> Callback {
    // Bound the request and the total time spent on an incomplete local connection.
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut request = [0; 8192];
    let mut used = 0;
    while used < request.len() && check_interrupt().is_ok() {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || stream.set_read_timeout(Some(remaining)).is_err() {
            break;
        }
        match stream.read(&mut request[used..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => used += n,
        }
        let mut headers = [httparse::EMPTY_HEADER; 64];
        let mut parsed = httparse::Request::new(&mut headers);
        match parsed.parse(&request[..used]) {
            Ok(httparse::Status::Partial) => continue,
            Ok(httparse::Status::Complete(_)) => {
                let mut hosts = parsed
                    .headers
                    .iter()
                    .filter(|h| h.name.eq_ignore_ascii_case("Host"));
                if parsed.method == Some("GET")
                    && hosts.next().map(|h| h.value) == Some(host.as_bytes())
                    && hosts.next().is_none()
                {
                    return parse_callback(parsed.path.unwrap_or_default(), state);
                }
                break;
            }
            Err(_) => break,
        }
    }
    Callback::Ignore
}

fn parse_callback(target: &str, expected_state: &str) -> Callback {
    let Some((CALLBACK, query)) = target.split_once('?') else {
        return Callback::Ignore;
    };
    let (mut state, mut code, mut error) = (None, None, None);
    for param in query.split('&') {
        let Some((key, value)) = param.split_once('=') else {
            continue;
        };
        let slot = match key {
            "state" => &mut state,
            "code" => &mut code,
            "error" => &mut error,
            _ => continue,
        };
        let Ok(value) = percent_decode_str(&value.replace('+', " "))
            .decode_utf8()
            .map(|s| s.into_owned())
        else {
            return Callback::Ignore;
        };
        if value.is_empty() || slot.replace(value).is_some() {
            return Callback::Ignore;
        }
    }
    if state.as_deref() != Some(expected_state) {
        return Callback::Ignore;
    }
    match (code, error) {
        (Some(code), None) => Callback::Code(code),
        (None, Some(_)) => Callback::Denied,
        _ => Callback::Ignore,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/browser_login.rs"]
mod tests;
