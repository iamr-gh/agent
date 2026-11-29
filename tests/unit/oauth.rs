use super::*;
use std::io::{BufRead, BufReader, Read};
use std::net::TcpListener;

fn token(claims: Value) -> String {
    format!(
        "e30.{}.signature",
        URL_SAFE_NO_PAD.encode(claims.to_string())
    )
}

#[test]
fn device_flow_exchanges_code_and_refreshes_against_mock_server() {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let issuer = format!("http://{}", server.local_addr().unwrap());
    let access = token(json!({"exp": 2_000_000_000_u64}));
    let id = token(json!({"https://api.openai.com/auth": {"chatgpt_account_id": "acct-test"}}));
    let worker = std::thread::spawn(move || {
        for (path, expected, status, reply) in [
            (
                "/api/accounts/deviceauth/usercode",
                CLIENT_ID,
                "200 OK",
                json!({"device_auth_id":"fixture", "usercode":"CODE-123", "interval":"1"}),
            ),
            (
                "/api/accounts/deviceauth/token",
                "CODE-123",
                "404 Not Found",
                json!({}),
            ),
            (
                "/api/accounts/deviceauth/token",
                "CODE-123",
                "200 OK",
                json!({"authorization_code":"fake-grant", "code_verifier":"fake-verifier"}),
            ),
            (
                "/oauth/token",
                "code=fake-grant&code_verifier=fake-verifier",
                "200 OK",
                json!({"access_token":access,"id_token":id,"refresh_token":"first-refresh"}),
            ),
            (
                "/oauth/token",
                "\"grant_type\":\"refresh_token\",\"refresh_token\":\"first-refresh\"",
                "200 OK",
                json!({"access_token":access,"id_token":id,"refresh_token":"rotated-refresh"}),
            ),
        ] {
            let (mut stream, _) = server.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            assert_eq!(line.trim_end(), format!("POST {path} HTTP/1.1"));
            let mut length = None;
            loop {
                line.clear();
                assert_ne!(reader.read_line(&mut line).unwrap(), 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = Some(value.trim().parse::<usize>().unwrap());
                }
            }
            let mut bytes = vec![0; length.unwrap()];
            reader.read_exact(&mut bytes).unwrap();
            assert!(String::from_utf8(bytes).unwrap().contains(expected));
            let reply = reply.to_string();
            write!(
                stream,
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
        }
    });
    let oauth = OAuth::new(&issuer);
    let signed_in = oauth
        .device_login(|code| {
            assert_eq!(code, "CODE-123");
            Ok(())
        })
        .unwrap();
    assert_eq!(signed_in["account_id"], "acct-test");
    assert_eq!(signed_in["expires_at_ms"], 2_000_000_000_000_u64);
    assert_eq!(signed_in["refresh_token"], "first-refresh");
    let refreshed = oauth
        .refresh(signed_in["refresh_token"].as_str().unwrap())
        .unwrap();
    assert_eq!(refreshed["refresh_token"], "rotated-refresh");
    worker.join().unwrap();
}
