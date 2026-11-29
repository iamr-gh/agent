use super::*;
use serde_json::json;
use std::io::{BufRead, BufReader};

#[test]
fn uses_rfc7636_sha256_challenge() {
    assert_eq!(
        challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
        "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
    );
}

#[test]
fn callbacks_require_the_correct_path_and_one_matching_state() {
    for invalid in [
        "/other?state=expected&code=code",
        "/auth/callback?code=code",
        "/auth/callback?state=wrong&code=code",
        "/auth/callback?state=expected&state=wrong&code=code",
        "/auth/callback?state=expected&code=code&code=second",
        "/auth/callback?state=expected&error=denied&code=code",
    ] {
        assert_eq!(parse_callback(invalid, "expected"), Callback::Ignore);
    }
    assert_eq!(
        parse_callback(
            "/auth/callback?state=expected&error=access_denied",
            "expected"
        ),
        Callback::Denied
    );
    assert_eq!(
        parse_callback("/auth/callback?state=expected&code=ab%2B%2F", "expected"),
        Callback::Code("ab+/".into())
    );
}

fn param<'a>(query: &'a str, name: &str) -> std::borrow::Cow<'a, str> {
    let value = query
        .split('&')
        .filter_map(|p| p.split_once('='))
        .find(|(k, _)| *k == name)
        .unwrap()
        .1;
    percent_decode_str(value).decode_utf8().unwrap()
}

#[test]
fn browser_callback_exchanges_code_with_the_original_redirect_and_verifier() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let server = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let issuer = format!("http://{}", server.local_addr().unwrap());
    let oauth = OAuth::new(&issuer);
    let profile = std::thread::scope(|scope| {
        browser_login(&oauth, &issuer, listener, |url, port| {
            let query = url.split_once('?').unwrap().1;
            let state = param(query, "state").into_owned();
            let redirect = param(query, "redirect_uri").into_owned();
            let expected_challenge = param(query, "code_challenge").into_owned();
            assert_eq!(param(query, "code_challenge_method"), "S256");
            assert_eq!(redirect, format!("http://127.0.0.1:{port}/auth/callback"));
            scope.spawn(move || {
                let mut invalid = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
                invalid.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                write!(invalid, "GET /auth/callback?state=wrong&code=ignore HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").unwrap();
                let mut result = String::new();
                invalid.read_to_string(&mut result).unwrap();
                assert!(result.starts_with("HTTP/1.1 400"));

                let mut callback = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
                callback.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                write!(callback, "GET /auth/callback?state={state}&code=sample%2Bcode HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").unwrap();
                server.set_nonblocking(true).unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                let (mut stream, _) = loop {
                    match server.accept() {
                        Ok(s) => break s,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock && Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
                        Err(e) => panic!("no token exchange: {e}"),
                    }
                };
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut input = BufReader::new(&mut stream);
                let mut line = String::new();
                input.read_line(&mut line).unwrap();
                assert_eq!(line, "POST /oauth/token HTTP/1.1\r\n");
                let mut length = None;
                loop {
                    line.clear();
                    assert_ne!(input.read_line(&mut line).unwrap(), 0);
                    if line == "\r\n" { break; }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = Some(value.trim().parse::<usize>().unwrap());
                    }
                }
                let mut body = vec![0; length.unwrap()];
                input.read_exact(&mut body).unwrap();
                let body = std::str::from_utf8(&body).unwrap();
                assert_eq!(param(body, "grant_type"), "authorization_code");
                assert_eq!(param(body, "client_id"), CLIENT_ID);
                assert_eq!(param(body, "redirect_uri"), redirect);
                assert_eq!(param(body, "code"), "sample+code");
                let verifier = param(body, "code_verifier");
                assert_ne!(verifier, state);
                assert_eq!(challenge(&verifier), expected_challenge);
                let claim = URL_SAFE_NO_PAD.encode(json!({"exp":2_000_000_000_u64,"https://api.openai.com/auth":{"chatgpt_account_id":"test-account"}}).to_string());
                let tokens = json!({"access_token":format!("e30.{claim}.signature"), "refresh_token":"test-refresh"}).to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{tokens}", tokens.len()).unwrap();
                result.clear();
                callback.read_to_string(&mut result).unwrap();
                assert!(result.starts_with("HTTP/1.1 200"));
            });
            Ok(())
        }).unwrap()
    });
    assert_eq!(profile["account_id"], "test-account");
    assert_eq!(profile["refresh_token"], "test-refresh");
}
