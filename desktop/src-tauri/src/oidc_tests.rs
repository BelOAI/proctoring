//! A public-client provider fixture with a one-use authorization code.
//! Only the test binary accepts loopback HTTP discovery.
use super::*;
use std::{
    collections::HashMap,
    io::{BufRead, BufReader, Read, Write},
    net::TcpListener,
    thread,
};

fn flow(portable: bool) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let root = format!("http://{}", server.local_addr().unwrap());
    let issuer = format!("{root}/tenant/");
    let callback = portable
        .then(crate::portable::Callback::bind)
        .transpose()
        .unwrap();
    let (verifier, challenge) = pkce_pair();
    let pending = PendingAuthorization {
        exchange_started: false,
        require_issuer: portable,
        loopback_port: callback.as_ref().map(crate::portable::Callback::port),
        state: random_token(),
        code_verifier: verifier,
        code: None,
        access_token: None,
        issuer: issuer.clone(),
        client_id: "contest-app".into(),
        api_base: "https://api.example/v1".into(),
        requested_entitlement: None,
        previous_collection: None,
        entitlement_id: None,
        idempotency_key: Uuid::new_v4(),
        created_at: unix_time().unwrap(),
    };
    let redirect = pending.redirect_uri();
    let expected_redirect = redirect.clone();
    let expected_challenge = challenge.clone();
    let fixture = thread::spawn(move || {
        let metadata = serde_json::json!({
            "issuer": issuer,
            "authorization_endpoint": format!("{root}/authorize"),
            "token_endpoint": format!("{root}/token"),
            "authorization_response_iss_parameter_supported": portable,
        });
        let mut consumed = false;
        // Initial discovery, exchange and a provider-level replay rejection.
        for _ in 0..5 {
            let (mut socket, _) = server.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut r = BufReader::new(&socket);
            let mut first = String::new();
            r.read_line(&mut first).unwrap();
            let mut len = 0;
            loop {
                let mut line = String::new();
                assert!(r.read_line(&mut line).unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            let (status, body) =
                if first.starts_with("GET /tenant/.well-known/openid-configuration ") {
                    ("200 OK", metadata.clone())
                } else {
                    assert!(first.starts_with("POST /token "));
                    let mut body = vec![0; len];
                    r.read_exact(&mut body).unwrap();
                    let form: HashMap<String, String> =
                        url::form_urlencoded::parse(&body).into_owned().collect();
                    assert_eq!(form["grant_type"], "authorization_code");
                    assert_eq!(form["client_id"], "contest-app");
                    assert_eq!(form["redirect_uri"], expected_redirect);
                    assert_eq!(form["code"], "single-use");
                    assert!(!form.contains_key("client_secret"));
                    assert_eq!(
                        URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes())),
                        expected_challenge
                    );
                    if consumed {
                        (
                            "400 Bad Request",
                            serde_json::json!({"error":"invalid_grant"}),
                        )
                    } else {
                        consumed = true;
                        (
                            "200 OK",
                            serde_json::json!({"token_type":"Bearer","access_token":"test-token"}),
                        )
                    }
                };
            write!(socket,"HTTP/1.1 {status}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{body}",body.to_string().len()).unwrap();
        }
    });
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (endpoint, _, required) = discover(&http_client().unwrap(), &pending.issuer)
                .await
                .unwrap();
            assert_eq!(required, pending.require_issuer);
            let url =
                authorization_request(endpoint, &pending, &challenge, Some("contest-api")).unwrap();
            let pairs: HashMap<_, _> = url.query_pairs().into_owned().collect();
            assert_eq!(pairs["redirect_uri"], redirect);
            assert_eq!(pairs["state"], pending.state);
            assert_eq!(pairs["code_challenge_method"], "S256");
            assert_eq!(pairs["code_challenge"], challenge);
            assert_eq!(pairs["audience"], "contest-api");
            let copy = || serde_json::from_slice(&serde_json::to_vec(&pending).unwrap()).unwrap();
            let link = format!("{redirect}?code=single-use&state={}", pending.state);
            assert!(checked_callback(&link.replace(&pending.state, "wrong"), copy()).is_err());
            assert!(
                checked_callback(&format!("{link}&iss=https://foreign.example"), copy()).is_err()
            );
            let link = if let Some(callback) = callback {
                assert!(checked_callback(&link, copy()).is_err());
                receive_after_invalid_returns(callback, &pending)
            } else {
                link
            };
            let response = checked_callback(&link, copy()).unwrap();
            assert_eq!(
                exchange_code(&response.pending, &response.code)
                    .await
                    .unwrap()
                    .as_str(),
                "test-token"
            );
            assert!(exchange_code(&response.pending, &response.code)
                .await
                .is_err());
        });
    fixture.join().unwrap();
}

fn receive_after_invalid_returns(
    callback: crate::portable::Callback,
    pending: &PendingAuthorization,
) -> String {
    let redirect = pending.redirect_uri();
    let port = callback.port();
    let query = format!("code=single-use&state={}", pending.state);
    let valid = format!("{query}&iss={}", pending.issuer);
    let client = thread::spawn(move || {
        for (request, accepted) in [
            (query, false),
            (format!("{valid}&iss=other"), false),
            (valid.replace("/tenant/", "/other/"), false),
            (valid, true),
        ] {
            let mut socket = std::net::TcpStream::connect(("127.0.0.1", port)).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let path = format!("/oauth/callback?{request}");
            let host = format!("127.0.0.1:{port}");
            write!(socket, "GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n").unwrap();
            let mut reply = String::new();
            socket.read_to_string(&mut reply).unwrap();
            assert_eq!(reply.starts_with("HTTP/1.1 200"), accepted);
            assert!(!reply.contains("single-use"));
        }
    });
    let result = callback.receive(
        Duration::from_secs(10),
        || true,
        |link| valid_return(link, &redirect, &pending.issuer, true, &pending.state).is_ok(),
    );
    client.join().unwrap();
    result.unwrap()
}

#[test]
fn discovery_pkce_and_token_exchange_for_both_callback_modes() {
    flow(false);
    flow(true);
}
