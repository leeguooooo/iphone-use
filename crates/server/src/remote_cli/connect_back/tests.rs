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
    let token = server::relay_client::connect_back::upgrade_token(key, id);
    request
        .headers_mut()
        .insert(header::AUTHORIZATION, format!("Bearer {token}").parse()?);
    let (mut socket, _) =
        tokio_tungstenite::client_async(request, TcpStream::connect(addr).await?).await?;
    let Some(Ok(Message::Text(challenge))) = socket.next().await else {
        bail!("missing challenge")
    };
    let proof =
        server::relay_client::connect_back::proof(key, id, &challenge).context("challenge")?;
    socket.send(Message::Text(proof.into())).await?;
    Ok(socket)
}
fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap()
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

#[test]
fn official_relay_client_round_trip() {
    runtime().block_on(async {
        let pair = phone();
        let agent = pair.agent.clone();
        let tmp = tempfile::tempdir().unwrap();
        let tunnel = listener().await;
        let address = tunnel.local_addr().unwrap();
        let origin = format!("http://{address}");
        runtime_dir::write_secret(
            tmp.path(),
            FILE,
            &serde_json::to_vec(&json!({"origin":origin,"id":pair.id,"key":pair.key})).unwrap(),
        )
        .unwrap();
        let daemon = random(32).unwrap();
        let expected = daemon.clone();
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
                "/agent/actions",
                post(move |h: HeaderMap, q: Uri, b: Bytes| async move {
                    assert!(authorized(&h, &expected));
                    assert_eq!(h["x-phone-owner-process"], "test-process");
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
        // The receiver must reject these before even checking for a phone.
        for (method, path) in [
            (Method::POST, "login"),
            (Method::POST, "schedules"),
            (Method::PATCH, "schedules/item"),
            (Method::POST, "phone-daemon/pair"),
            (Method::PUT, "app-notes"),
            (Method::POST, "home-layout"),
        ] {
            assert_eq!(
                c.request(method, format!("{root}/agent/{path}"))
                    .bearer_auth(&agent)
                    .send()
                    .await
                    .unwrap()
                    .status(),
                404
            );
        }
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
            c.post(format!("{root}/agent/actions"))
                .bearer_auth(&agent)
                .send()
                .await
                .unwrap()
                .status(),
            503
        );
        server::relay_client::spawn_paired(origin, tmp.path().join(FILE), id, port, daemon);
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
            .post(format!("{root}/agent/actions?check=1"))
            .bearer_auth(agent)
            .header("x-phone-owner", "test-session")
            .header("x-phone-owner-process", "test-process")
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
fn silent_open_link_replacement_fails_pending_command_without_replay() {
    runtime().block_on(async {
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
            .post(format!("{root}/agent/actions"))
            .bearer_auth(&agent)
            .header("x-phone-owner-process", "sender")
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
        let wire = frame.to_text().unwrap();
        assert!(!wire.contains(&agent) && !wire.contains("authorization"));
        assert!(wire.contains("x-phone-owner-process"));
        // Keep the old client open and silent. The pending request has
        // a longer HTTP timeout, so only replacement can end it here.
        let mut new = attach(address, &id, &key).await.unwrap();
        new.send(Message::Text("ping".into())).await.unwrap();
        assert_eq!(
            new.next().await.unwrap().unwrap().to_text().unwrap(),
            "pong"
        );
        let r = timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(r.status(), 502);
        let body = r.json::<Value>().await.unwrap();
        assert_eq!(body["outcome"], "unknown");
        assert_eq!(body["retry_allowed"], false);
        assert!(
            timeout(Duration::from_millis(75), new.next())
                .await
                .is_err()
        );
        drop(s);
    });
}

#[test]
fn pairing_operations_serialize_and_stale_owners_cannot_clear_new_enrollments() {
    let home = tempfile::tempdir().unwrap();
    let guard = pairing_guard(home.path()).unwrap();
    assert!(pairing_guard(home.path()).is_err());
    drop(guard);
    let _next = pairing_guard(home.path()).unwrap();
    let old = Pairing {
        device: "fixture".into(),
        bundle_id: "fixture.xctrunner".into(),
        phone: phone(),
    };
    let newer = Pairing {
        device: old.device.clone(),
        bundle_id: old.bundle_id.clone(),
        phone: phone(),
    };
    let bytes = serde_json::to_vec(&newer.enrollment(json!({}))).unwrap();
    assert!(newer.owns_enrollment(&bytes));
    assert!(!old.owns_enrollment(&bytes));
    assert!(!old.owns_enrollment(b"{}"));
}

#[test]
fn pairing_rotates_both_secrets_and_keeps_the_previous_pair_if_transfer_fails() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    let enroll = |ok: bool| {
        pair(
            dir,
            "https://receiver.example".into(),
            "test-device".into(),
            "org.example.demo.xctrunner".into(),
            |p| {
                let json = p.enrollment(json!({}));
                assert!(json.get("agent").is_none());
                assert!(!json.to_string().contains(&p.phone.agent));
                ensure!(ok, "transfer failed");
                Ok(())
            },
        )
    };
    enroll(true).unwrap();
    let first = load(dir).unwrap().phone;
    assert!(enroll(false).is_err());
    assert!(load(dir).unwrap().phone == first);
    enroll(true).unwrap();
    let next = load(dir).unwrap().phone;
    assert!(next.key != first.key && next.agent != first.agent && next.id != first.id);
    assert!(forget(dir, false, |_| bail!("phone unavailable")).is_err());
    assert!(load(dir).unwrap().phone == next);
    forget(dir, true, |_| {
        panic!("local revocation must not require the phone")
    })
    .unwrap();
    assert!(!dir.join(FILE).exists());
}

#[test]
fn revocation_stops_an_existing_receiver() {
    runtime().block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let p = Pairing {
            phone: phone(),
            device: "test".into(),
            bundle_id: "test.xctrunner".into(),
        };
        runtime_dir::write_secret(dir.path(), FILE, &serde_json::to_vec(&p).unwrap()).unwrap();
        let watch = revoked(dir.path(), &p.phone);
        tokio::pin!(watch);
        assert!(
            timeout(Duration::from_millis(30), &mut watch)
                .await
                .is_err()
        );
        forget(dir.path(), true, |_| unreachable!()).unwrap();
        timeout(Duration::from_secs(2), watch).await.unwrap();
    });
}

#[test]
fn new_phone_can_connect_while_older_handshakes_stall() {
    runtime().block_on(async {
        let p = phone();
        let tunnel = listener().await;
        let addr = tunnel.local_addr().unwrap();
        let api = listener().await;
        tokio::spawn(serve(tunnel, api, p.clone()));
        let mut stalled = Vec::new();
        for _ in 0..16 {
            stalled.push(TcpStream::connect(addr).await.unwrap());
        }
        let mut peer = timeout(Duration::from_secs(1), attach(addr, &p.id, &p.key))
            .await
            .unwrap()
            .unwrap();
        peer.send(Message::Text("ping".into())).await.unwrap();
        let response = timeout(Duration::from_secs(1), peer.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(response.to_text().unwrap(), "pong");
        drop(stalled);
    });
}

fn pending() -> (Pending, oneshot::Receiver<Response>) {
    let (reply, rx) = oneshot::channel();
    (
        Pending {
            reply,
            head: None,
            body: Vec::new(),
        },
        rx,
    )
}

#[test]
fn broken_or_streaming_response_cancels_only_its_request() {
    let (good, mut complete) = pending();
    let mut calls = HashMap::from([(1, good)]);
    let text = |v: Value| Message::Text(v.to_string().into());
    let head = |id| text(json!({"id":id,"t":"res","s":200,"h":[]}));
    receive(&mut calls, head(1)).unwrap();
    for frame in [
        text(json!({"id":2,"t":"unexpected"})),
        text(json!({"id":2,"t":"end"})),
        text(json!({"id":2,"t":"res","s":99999})),
        text(
            json!({"id":2,"t":"res","s":200,"h":[["content-type","multipart/x-mixed-replace; boundary=test"]]}),
        ),
        Message::Binary(vec![0, 0, 0, 2, 1].into()),
    ] {
        let (bad, mut failed) = pending();
        calls.insert(2, bad);
        let cancel = receive(&mut calls, frame).unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&cancel).unwrap(),
            json!({"t":"cancel","id":2})
        );
        assert_eq!(failed.try_recv().unwrap().status(), 502);
        assert!(calls.contains_key(&1));
    }
    let (mut short, mut truncated) = pending();
    short.head = Some(Response::builder().status(200));
    short.body.extend_from_slice(b"partial");
    calls.insert(4, short);
    let cancel = receive(&mut calls, text(json!({"id":4,"t":"fail"})))
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&cancel).unwrap(),
        json!({"t":"cancel","id":4})
    );
    assert_eq!(truncated.try_recv().unwrap().status(), 502);
    let (mut large, mut failed) = pending();
    large.head = Some(Response::builder());
    large.body.resize(MAX_RESPONSE, 0);
    calls.insert(3, large);
    let cancel = receive(&mut calls, Message::Binary(vec![0, 0, 0, 3, 4].into()))
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&cancel).unwrap(),
        json!({"t":"cancel","id":3})
    );
    assert_eq!(failed.try_recv().unwrap().status(), 502);
    assert!(receive(&mut calls, head(3)).unwrap().is_none());
    receive(&mut calls, text(json!({"id":1,"t":"end"}))).unwrap();
    assert_eq!(complete.try_recv().unwrap().status(), 200);
    assert!(calls.is_empty());
}
