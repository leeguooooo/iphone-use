use super::*;
use axum::routing::{get, post};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

#[test]
fn requires_https_origin_and_independent_credentials() {
    for bad in [
        "http://example.org",
        "https://me:pass@example.org",
        "https://a.b/x",
        "https://a.b?x",
        "https://a.b#x",
    ] {
        assert!(origin(bad).is_err());
    }
    assert_eq!(
        origin("https://Example.org:8443/").unwrap(),
        "https://example.org:8443"
    );
    let mut headers = HeaderMap::new();
    headers.insert("authorization", "Bearer one".parse().unwrap());
    assert!(authorized(&headers, "one"));
    assert!(!authorized(&headers, "two"));
    headers.append("authorization", "Bearer one".parse().unwrap());
    assert!(!authorized(&headers, "one"));
}

async fn listener() -> TcpListener {
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap()
}
fn phone() -> Phone {
    Phone {
        id: random(16).unwrap(),
        origin: "https://example.org".into(),
        key: random(32).unwrap(),
        agent: random(32).unwrap(),
    }
}
async fn attach(
    addr: std::net::SocketAddr,
    id: &str,
    key: &str,
) -> Result<WebSocketStream<TcpStream>> {
    let mut request = format!("ws://{addr}/t/{id}").into_client_request()?;
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, format!("Bearer {key}").parse()?);
    Ok(
        tokio_tungstenite::client_async(request, TcpStream::connect(addr).await?)
            .await?
            .0,
    )
}
fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}

#[test]
fn official_relay_client_round_trip() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let pair = phone();
            let agent = pair.agent.clone();
            let tmp = tempfile::tempdir().unwrap();
            runtime_dir::write_secret(
                tmp.path(),
                "relay-identity.json",
                &serde_json::to_vec(&json!({"id":pair.id,"key":pair.key})).unwrap(),
            )
            .unwrap();
            let tunnel = listener().await;
            let address = tunnel.local_addr().unwrap();
            let api = listener().await;
            let root = format!("http://{}", api.local_addr().unwrap());
            let device = listener().await;
            let port = device.local_addr().unwrap().port();
            let router = Router::new()
                .route(
                    "/agent/status",
                    get(|| async { Json(json!({"ok":true,"drivable":true})) }),
                )
                .route(
                    "/agent/action",
                    post(|h: HeaderMap, q: Uri, b: Bytes| async move {
                        assert_eq!(h["x-phone-owner"], "test-session");
                        assert_eq!(h["x-phone-control"], "1");
                        assert_eq!(q.query(), Some("check=1"));
                        assert_eq!(&b[..], b"test body");
                        assert!(!h.contains_key("cookie"));
                        (StatusCode::OK, vec![12u8; 1024 * 1024 + 1])
                    }),
                );
            tokio::spawn(async move { axum::serve(device, router).await.unwrap() });
            let id = pair.id.clone();
            tokio::spawn(serve(tunnel, api, pair));
            let c = client();
            let status = || c.get(format!("{root}/agent/status")).bearer_auth(&agent);
            assert_eq!(
                c.get(format!("{root}/agent/status"))
                    .send()
                    .await
                    .unwrap()
                    .status(),
                401
            );
            assert_eq!(
                status()
                    .header("origin", "https://example.org")
                    .send()
                    .await
                    .unwrap()
                    .status(),
                401
            );
            assert_eq!(
                c.get(format!("{root}/login"))
                    .bearer_auth(&agent)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                404
            );
            assert!(attach(address, &id, &agent).await.is_err());
            assert_eq!(
                status()
                    .send()
                    .await
                    .unwrap()
                    .json::<Value>()
                    .await
                    .unwrap()["transport"],
                "offline"
            );
            assert_eq!(
                c.post(format!("{root}/agent/action"))
                    .bearer_auth(&agent)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                503
            );
            server::relay_client::spawn(
                move || Some(format!("http://{address}")),
                tmp.path().to_path_buf(),
                port,
            );
            timeout(Duration::from_secs(5), async {
                loop {
                    let v = status()
                        .send()
                        .await
                        .unwrap()
                        .json::<Value>()
                        .await
                        .unwrap();
                    if v["drivable"] == true {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
            })
            .await
            .unwrap();
            let r = c
                .post(format!("{root}/agent/action?check=1"))
                .bearer_auth(agent)
                .header("x-phone-owner", "test-session")
                .header("x-phone-control", "1")
                .header("cookie", "omitted")
                .body("test body")
                .send()
                .await
                .unwrap();
            assert_eq!(
                r.bytes().await.unwrap().as_ref(),
                vec![12u8; 1024 * 1024 + 1].as_slice()
            );
        });
}

#[test]
fn link_replacement_never_replays_an_inflight_command() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let p = phone();
            let (id, key, agent) = (p.id.clone(), p.key.clone(), p.agent.clone());
            let tunnel = listener().await;
            let address = tunnel.local_addr().unwrap();
            let api = listener().await;
            let root = format!("http://{}", api.local_addr().unwrap());
            tokio::spawn(serve(tunnel, api, p));
            let mut s = attach(address, &id, &key).await.unwrap();
            s.send(Message::Text("ping".into())).await.unwrap();
            assert_eq!(s.next().await.unwrap().unwrap().to_text().unwrap(), "pong");
            let call = client()
                .post(format!("{root}/agent/action"))
                .bearer_auth(agent)
                .send();
            let task = tokio::spawn(call);
            let frame = timeout(Duration::from_secs(2), s.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(frame.to_text().unwrap()).unwrap()["t"],
                "req"
            );
            let mut new = attach(address, &id, &key).await.unwrap();
            new.send(Message::Text("ping".into())).await.unwrap();
            assert_eq!(
                new.next().await.unwrap().unwrap().to_text().unwrap(),
                "pong"
            );
            let r = task.await.unwrap().unwrap();
            assert_eq!(r.status(), 502);
            let body = r.json::<Value>().await.unwrap();
            assert_eq!(body["outcome"], "unknown");
            assert_eq!(body["retry_allowed"], false);
        });
}
