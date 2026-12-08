use std::time::Duration;

use dunder::config::LightningBoxConfig;
use dunder::{App, AppHandle};
use dunder_e2e::{
    TEST_DOMAIN, TempDir, dunder_lnd_node, sign_wallet_request, start_dunder_for_node,
    wallet_lnd_node, with_cluster, write_dunder_config_with_lightning_box,
};
use reqwest::Client;
use serde_json::{Value, json};

async fn box_user_count(app: &AppHandle) -> Result<i64, dunder::db::DbError> {
    app.db()
        .call(|conn| {
            let count: i64 =
                conn.query_row("SELECT COUNT(*) FROM box_user", [], |row| row.get(0))?;
            Ok(count)
        })
        .await
}

/// Runs the Lightning Box LB1 end-to-end scenario on one shared 3-node regtest cluster:
/// - `dunder`: Dunder's lnd node (`--store-final-htlc-resolutions`), funded on-chain.
/// - `alice`: wallet node with an open channel to `dunder`.
/// - `bob`: wallet node with no channel to `dunder`.
#[tokio::test]
async fn lightning_box_status_register_and_refusals() {
    let nodes = [
        dunder_lnd_node("dunder"),
        wallet_lnd_node("alice"),
        wallet_lnd_node("bob"),
    ];

    with_cluster(nodes, |cluster| async move {
        let temp_dir = TempDir::new("lightning-box").expect("create temp dir");

        cluster
            .fund_nodes_with_amount(["dunder"], 0.1)
            .await
            .expect("fund dunder");
        cluster
            .open_channel_with_amount("dunder", "alice", 100_000)
            .await
            .expect("open confirmed dunder -> alice channel");

        let alice_pubkey = cluster
            .node("alice")
            .expect("alice node")
            .lnd()
            .public_key
            .clone();
        let bob_pubkey = cluster
            .node("bob")
            .expect("bob node")
            .lnd()
            .public_key
            .clone();

        let clients = cluster.connect_nodes().await.expect("connect lnd clients");
        let mut alice_lnd = clients.get_cloned("alice").expect("alice client");
        let mut bob_lnd = clients.get_cloned("bob").expect("bob client");

        let http = Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .expect("build reqwest client");

        let (config, _config_path) = write_dunder_config_with_lightning_box(
            &cluster,
            "dunder",
            temp_dir.path(),
            Some(LightningBoxConfig {
                enabled: true,
                domain: None,
                reserved_aliases: vec!["satoshi".to_string(), "admin".to_string()],
                max_connections: dunder::config::DEFAULT_LIGHTNING_BOX_MAX_CONNECTIONS,
            }),
        )
        .await
        .expect("write dunder config with lightningBox");

        let app = App::start(config.clone())
            .await
            .expect("start dunder with lightningBox enabled");
        let base_url = format!("http://{}", app.listen_addr());

        // CORS preflight works on enabled Lightning Box routes.
        let preflight = http
            .request(
                reqwest::Method::OPTIONS,
                format!("{base_url}/api/v1/box/register"),
            )
            .send()
            .await
            .expect("OPTIONS /api/v1/box/register");
        assert_eq!(preflight.status(), 200);
        assert_eq!(
            preflight
                .headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );

        // 1. Alice (has channel): status says unregistered and hasChannel: true.
        let alice_status_req = sign_wallet_request(
            &mut alice_lnd,
            &alice_pubkey,
            "/api/v1/box/status",
            json!({}),
        )
        .await
        .expect("sign alice status");
        let resp = http
            .post(format!("{base_url}/api/v1/box/status"))
            .json(&alice_status_req)
            .send()
            .await
            .expect("POST /api/v1/box/status as alice");
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.expect("parse alice status JSON");
        assert_eq!(body["status"], "OK");
        assert_eq!(body["paused"], false);
        assert_eq!(body["registered"], false);
        assert_eq!(body["hasChannel"], true);
        assert!(body.get("user").is_none());

        // 2. Invalid and reserved aliases are rejected before storing anything.
        let bad_alias_req = sign_wallet_request(
            &mut alice_lnd,
            &alice_pubkey,
            "/api/v1/box/register",
            json!({ "alias": "ab" }),
        )
        .await
        .expect("sign bad alias");
        let resp = http
            .post(format!("{base_url}/api/v1/box/register"))
            .json(&bad_alias_req)
            .send()
            .await
            .expect("POST invalid alias");
        assert_eq!(resp.status(), 400);
        let body: Value = resp.json().await.expect("parse invalid alias JSON");
        assert_eq!(body["code"], "INVALID_ALIAS");

        let reserved_req = sign_wallet_request(
            &mut alice_lnd,
            &alice_pubkey,
            "/api/v1/box/register",
            json!({ "alias": "Satoshi" }),
        )
        .await
        .expect("sign reserved alias");
        let resp = http
            .post(format!("{base_url}/api/v1/box/register"))
            .json(&reserved_req)
            .send()
            .await
            .expect("POST reserved alias");
        assert_eq!(resp.status(), 400);
        let body: Value = resp.json().await.expect("parse reserved alias JSON");
        assert_eq!(body["code"], "ALIAS_RESERVED");
        assert_eq!(box_user_count(&app).await.expect("user count"), 0);

        // 3. Alice registers "Alice1" (lower-cased to "alice1").
        let alice_reg_req = sign_wallet_request(
            &mut alice_lnd,
            &alice_pubkey,
            "/api/v1/box/register",
            json!({ "alias": "Alice1" }),
        )
        .await
        .expect("sign alice register");
        let resp = http
            .post(format!("{base_url}/api/v1/box/register"))
            .json(&alice_reg_req)
            .send()
            .await
            .expect("POST /api/v1/box/register as alice");
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.expect("parse alice register JSON");
        assert_eq!(body["status"], "OK");
        assert_eq!(body["user"]["alias"], "alice1");
        assert_eq!(body["user"]["address"], format!("alice1@{TEST_DOMAIN}"));
        assert_eq!(body["user"]["pubkey"], alice_pubkey);
        assert_eq!(body["user"]["blocked"], false);
        assert_eq!(box_user_count(&app).await.expect("user count"), 1);

        // 4. Exact same registration body sent twice is refused (replay).
        let replay_resp = http
            .post(format!("{base_url}/api/v1/box/register"))
            .json(&alice_reg_req)
            .send()
            .await
            .expect("POST replayed register");
        assert_eq!(replay_resp.status(), 409);
        let replay_body: Value = replay_resp.json().await.expect("parse replay JSON");
        assert_eq!(replay_body["code"], "REPLAYED_REQUEST");

        // 5. Alice status now reports registered with her user and address.
        let alice_status_after = sign_wallet_request(
            &mut alice_lnd,
            &alice_pubkey,
            "/api/v1/box/status",
            json!({}),
        )
        .await
        .expect("sign alice status after register");
        let resp = http
            .post(format!("{base_url}/api/v1/box/status"))
            .json(&alice_status_after)
            .send()
            .await
            .expect("POST status after register");
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.expect("parse status after register");
        assert_eq!(body["status"], "OK");
        assert_eq!(body["paused"], false);
        assert_eq!(body["registered"], true);
        assert!(body.get("hasChannel").is_none());
        assert_eq!(body["user"]["alias"], "alice1");
        assert_eq!(body["user"]["address"], format!("alice1@{TEST_DOMAIN}"));
        assert_eq!(body["user"]["pubkey"], alice_pubkey);
        assert_eq!(body["user"]["blocked"], false);

        // 6. Alice asking for a second alias is refused with ALREADY_REGISTERED + existing user.
        let alice_second_req = sign_wallet_request(
            &mut alice_lnd,
            &alice_pubkey,
            "/api/v1/box/register",
            json!({ "alias": "alice2" }),
        )
        .await
        .expect("sign alice second alias");
        let resp = http
            .post(format!("{base_url}/api/v1/box/register"))
            .json(&alice_second_req)
            .send()
            .await
            .expect("POST second alias as alice");
        assert_eq!(resp.status(), 409);
        let body: Value = resp.json().await.expect("parse ALREADY_REGISTERED JSON");
        assert_eq!(body["code"], "ALREADY_REGISTERED");
        assert_eq!(body["user"]["alias"], "alice1");
        assert_eq!(body["user"]["address"], format!("alice1@{TEST_DOMAIN}"));
        assert_eq!(box_user_count(&app).await.expect("user count"), 1);

        // 7. Bob (no channel): status says unregistered and hasChannel: false.
        let bob_status_req =
            sign_wallet_request(&mut bob_lnd, &bob_pubkey, "/api/v1/box/status", json!({}))
                .await
                .expect("sign bob status");
        let resp = http
            .post(format!("{base_url}/api/v1/box/status"))
            .json(&bob_status_req)
            .send()
            .await
            .expect("POST status as bob");
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.expect("parse bob status JSON");
        assert_eq!(body["registered"], false);
        assert_eq!(body["hasChannel"], false);

        // 8. Bob asking for a fresh alias is refused with NO_CHANNEL, and nothing is stored.
        let bob_fresh_req = sign_wallet_request(
            &mut bob_lnd,
            &bob_pubkey,
            "/api/v1/box/register",
            json!({ "alias": "bob123" }),
        )
        .await
        .expect("sign bob fresh alias");
        let resp = http
            .post(format!("{base_url}/api/v1/box/register"))
            .json(&bob_fresh_req)
            .send()
            .await
            .expect("POST fresh alias as bob");
        assert_eq!(resp.status(), 403);
        let body: Value = resp.json().await.expect("parse NO_CHANNEL JSON");
        assert_eq!(body["code"], "NO_CHANNEL");
        assert_eq!(box_user_count(&app).await.expect("user count"), 1);

        // 9. Bob asking for the taken alias is refused with ALIAS_TAKEN, and nothing is stored.
        let bob_taken_req = sign_wallet_request(
            &mut bob_lnd,
            &bob_pubkey,
            "/api/v1/box/register",
            json!({ "alias": "alice1" }),
        )
        .await
        .expect("sign bob taken alias");
        let resp = http
            .post(format!("{base_url}/api/v1/box/register"))
            .json(&bob_taken_req)
            .send()
            .await
            .expect("POST taken alias as bob");
        assert_eq!(resp.status(), 409);
        let body: Value = resp.json().await.expect("parse ALIAS_TAKEN JSON");
        assert_eq!(body["code"], "ALIAS_TAKEN");
        assert_eq!(box_user_count(&app).await.expect("user count"), 1);

        // 10. Request signed by bob carrying alice's pubkey is refused.
        let forged_req =
            sign_wallet_request(&mut bob_lnd, &alice_pubkey, "/api/v1/box/status", json!({}))
                .await
                .expect("sign forged request");
        let resp = http
            .post(format!("{base_url}/api/v1/box/status"))
            .json(&forged_req)
            .send()
            .await
            .expect("POST forged request");
        assert_eq!(resp.status(), 401);
        let body: Value = resp.json().await.expect("parse forged JSON");
        assert_eq!(body["code"], "INVALID_SIGNATURE");

        // 11. Persisted runtime pause (`box_setting.paused = 1`) is loaded at startup and
        // refuses registration with BOX_PAUSED while status reports `paused: true`.
        app.db()
            .call(|conn| {
                conn.execute("UPDATE box_setting SET paused = 1 WHERE id = 1", [])?;
                Ok(())
            })
            .await
            .expect("pause lightning box in sqlite");
        app.shutdown().await.expect("shutdown enabled dunder");

        let paused_app = App::start(config)
            .await
            .expect("restart dunder with box_setting.paused = 1");
        let paused_url = format!("http://{}", paused_app.listen_addr());

        let alice_paused_status = sign_wallet_request(
            &mut alice_lnd,
            &alice_pubkey,
            "/api/v1/box/status",
            json!({}),
        )
        .await
        .expect("sign alice status while paused");
        let resp = http
            .post(format!("{paused_url}/api/v1/box/status"))
            .json(&alice_paused_status)
            .send()
            .await
            .expect("POST status while paused");
        assert_eq!(resp.status(), 200);
        let body: Value = resp.json().await.expect("parse paused status JSON");
        assert_eq!(body["paused"], true);
        assert_eq!(body["registered"], true);

        let bob_paused_reg = sign_wallet_request(
            &mut bob_lnd,
            &bob_pubkey,
            "/api/v1/box/register",
            json!({ "alias": "bob999" }),
        )
        .await
        .expect("sign bob register while paused");
        let resp = http
            .post(format!("{paused_url}/api/v1/box/register"))
            .json(&bob_paused_reg)
            .send()
            .await
            .expect("POST register while paused");
        assert_eq!(resp.status(), 503);
        let body: Value = resp.json().await.expect("parse paused register JSON");
        assert_eq!(body["code"], "BOX_PAUSED");
        assert_eq!(box_user_count(&paused_app).await.expect("user count"), 1);

        paused_app.shutdown().await.expect("shutdown paused dunder");

        // 12. Dunder started without `lightningBox` answers 404 NOT_FOUND on both paths for
        // every method including OPTIONS.
        let disabled_dir = temp_dir.path().join("disabled");
        let disabled_app = start_dunder_for_node(&cluster, "dunder", &disabled_dir)
            .await
            .expect("start dunder without lightningBox");
        let disabled_url = format!("http://{}", disabled_app.listen_addr());

        for path in ["/api/v1/box/status", "/api/v1/box/register"] {
            for method in [reqwest::Method::POST, reqwest::Method::OPTIONS] {
                let resp = http
                    .request(method.clone(), format!("{disabled_url}{path}"))
                    .send()
                    .await
                    .expect("request disabled lightning box path");
                assert_eq!(
                    resp.status(),
                    404,
                    "expected 404 for {method} {path} when lightningBox is off"
                );
                let body: Value = resp.json().await.expect("parse 404 JSON");
                assert_eq!(body["code"], "NOT_FOUND");
            }
        }

        disabled_app
            .shutdown()
            .await
            .expect("shutdown disabled dunder");
        cluster
    })
    .await;
}

fn must<T, E: std::fmt::Display>(res: Result<T, E>, ctx: &str) -> T {
    match res {
        Ok(v) => v,
        Err(err) => panic!("{ctx}: {err}"),
    }
}

fn must_some<T>(opt: Option<T>, ctx: &str) -> T {
    match opt {
        Some(v) => v,
        None => panic!("{ctx}: expected Some"),
    }
}

async fn connect_and_auth_ws(
    addr: std::net::SocketAddr,
    signer: &mut lnd_grpc_rust::LndClient,
    pubkey: &str,
) -> (dunder_e2e::ws_client::TestWsClient, Value) {
    let mut ws = must(
        dunder_e2e::ws_client::TestWsClient::connect(addr, "/api/v1/box/connect").await,
        "connect ws",
    );
    let challenge_msg = must(ws.recv_json(Duration::from_secs(5)).await, "recv challenge");
    assert_eq!(challenge_msg["type"], "challenge");
    let challenge = must_some(challenge_msg["challenge"].as_str(), "challenge str").to_string();
    assert_eq!(challenge.len(), 64);

    let auth_body = must(
        sign_wallet_request(
            signer,
            pubkey,
            "/api/v1/box/connect",
            json!({ "challenge": challenge }),
        )
        .await,
        "sign ws challenge",
    );
    must(ws.send_text(&auth_body.to_string()).await, "send ws auth");

    let ready = must(ws.recv_json(Duration::from_secs(5)).await, "recv ready");
    assert_eq!(ready["type"], "ready");
    (ws, ready)
}

/// Runs the Lightning Box LB2 end-to-end scenario (WebSocket wallet connection, auth
/// refusals, connection replacement, LNURL-pay forwarding and payment over real lnd,
/// rule-breaking wallet answers, offline errors, shutdown, and disabled 404s).
#[tokio::test]
async fn lightning_box_ws_forwarding_and_refusals() {
    use dunder::lightning_box::LightningBoxTimings;
    use dunder_e2e::ws_client::TestWsClient;
    use lnd_grpc_rust::lnrpc::payment::PaymentStatus;
    use lnd_grpc_rust::lnrpc::{Invoice, PaymentHash};
    use lnd_grpc_rust::routerrpc::SendPaymentRequest;

    let nodes = [
        dunder_lnd_node("dunder"),
        wallet_lnd_node("alice"),
        wallet_lnd_node("bob"),
    ];

    with_cluster(nodes, |cluster| async move {
        let temp_dir = must(TempDir::new("lightning-box-ws"), "create temp dir");

        must(
            cluster.fund_nodes_with_amount(["dunder", "dunder"], 0.1).await,
            "fund dunder",
        );
        must(
            cluster.open_channel_with_amount("dunder", "alice", 100_000).await,
            "open dunder -> alice channel",
        );
        must(
            cluster.open_channel_with_amount("dunder", "bob", 100_000).await,
            "open dunder -> bob channel",
        );

        let alice_pubkey = must_some(cluster.node("alice"), "alice node")
            .lnd()
            .public_key
            .clone();
        let bob_pubkey = must_some(cluster.node("bob"), "bob node")
            .lnd()
            .public_key
            .clone();

        let clients = must(cluster.connect_nodes().await, "connect lnd clients");
        let mut dunder_lnd = must_some(clients.get_cloned("dunder"), "dunder client");
        let mut alice_lnd = must_some(clients.get_cloned("alice"), "alice client");
        let mut bob_lnd = must_some(clients.get_cloned("bob"), "bob client");

        let http = must(
            Client::builder().timeout(Duration::from_secs(20)).build(),
            "build reqwest client",
        );

        let (config, _config_path) = must(
            write_dunder_config_with_lightning_box(
                &cluster,
                "dunder",
                temp_dir.path(),
                Some(LightningBoxConfig {
                    enabled: true,
                    domain: None,
                    reserved_aliases: vec![],
                    max_connections: 100,
                }),
            )
            .await,
            "write dunder config",
        );

        let box_timings = LightningBoxTimings {
            auth_timeout: Duration::from_secs(2),
            forward_timeout: Duration::from_secs(3),
            ..LightningBoxTimings::default()
        };
        let app = must(
            App::start_with_box_timings(config, box_timings).await,
            "start dunder with lightningBox enabled",
        );
        let listen_addr = app.listen_addr();
        let base_url = format!("http://{listen_addr}");

        // Register alice (bob remains unregistered until the cross-wallet test below).
        let alice_reg = must(
            sign_wallet_request(
                &mut alice_lnd,
                &alice_pubkey,
                "/api/v1/box/register",
                json!({ "alias": "alice1" }),
            )
            .await,
            "sign alice register",
        );
        let resp = must(
            http.post(format!("{base_url}/api/v1/box/register"))
                .json(&alice_reg)
                .send()
                .await,
            "POST /api/v1/box/register",
        );
        assert_eq!(resp.status(), 200);
        let reg_body: Value = must(resp.json().await, "parse register body");
        assert!(reg_body["user"].get("payId").is_none());

        // 1. Connection that does not answer the challenge gets only the challenge and is closed.
        let mut idle_ws = must(
            TestWsClient::connect(listen_addr, "/api/v1/box/connect").await,
            "connect idle ws",
        );
        let ch = must(
            idle_ws.recv_json(Duration::from_secs(2)).await,
            "recv idle challenge",
        );
        assert_eq!(ch["type"], "challenge");
        let close_code = must(
            idle_ws.expect_closed(Duration::from_secs(5)).await,
            "unauthenticated connection should close after auth_timeout",
        );
        assert_eq!(close_code, Some(1008));

        // 2. Signed answer of conn1 sent on conn2 (different challenge) is refused.
        let mut ws1 = must(
            TestWsClient::connect(listen_addr, "/api/v1/box/connect").await,
            "connect ws1",
        );
        let ch1 = must(ws1.recv_json(Duration::from_secs(2)).await, "recv ch1");
        let ch1_val = must_some(ch1["challenge"].as_str(), "ch1 str").to_string();

        let mut ws2 = must(
            TestWsClient::connect(listen_addr, "/api/v1/box/connect").await,
            "connect ws2",
        );
        let _ch2 = must(ws2.recv_json(Duration::from_secs(2)).await, "recv ch2");
        let signed_for_ws1 = must(
            sign_wallet_request(
                &mut alice_lnd,
                &alice_pubkey,
                "/api/v1/box/connect",
                json!({ "challenge": ch1_val }),
            )
            .await,
            "sign ch1",
        );
        must(
            ws2.send_text(&signed_for_ws1.to_string()).await,
            "send ch1 answer on ws2",
        );
        assert_eq!(
            must(ws2.expect_closed(Duration::from_secs(3)).await, "ws2 closed"),
            Some(1008)
        );
        drop(ws1);

        // 3. Answer signed by bob's key claiming alice's pubkey is refused.
        let mut ws_forged = must(
            TestWsClient::connect(listen_addr, "/api/v1/box/connect").await,
            "connect ws_forged",
        );
        let ch_f = must(
            ws_forged.recv_json(Duration::from_secs(2)).await,
            "recv ch_f",
        );
        let ch_f_val = must_some(ch_f["challenge"].as_str(), "ch_f str").to_string();
        let forged_auth = must(
            sign_wallet_request(
                &mut bob_lnd,
                &alice_pubkey,
                "/api/v1/box/connect",
                json!({ "challenge": ch_f_val }),
            )
            .await,
            "sign forged ws auth",
        );
        must(
            ws_forged.send_text(&forged_auth.to_string()).await,
            "send forged ws auth",
        );
        assert_eq!(
            must(
                ws_forged.expect_closed(Duration::from_secs(3)).await,
                "ws_forged closed"
            ),
            Some(1008)
        );

        // 4. Unregistered wallet (bob) is refused.
        let mut ws_unreg = must(
            TestWsClient::connect(listen_addr, "/api/v1/box/connect").await,
            "connect ws_unreg",
        );
        let ch_u = must(
            ws_unreg.recv_json(Duration::from_secs(2)).await,
            "recv ch_u",
        );
        let ch_u_val = must_some(ch_u["challenge"].as_str(), "ch_u str").to_string();
        let unreg_auth = must(
            sign_wallet_request(
                &mut bob_lnd,
                &bob_pubkey,
                "/api/v1/box/connect",
                json!({ "challenge": ch_u_val }),
            )
            .await,
            "sign bob unreg ws auth",
        );
        must(
            ws_unreg.send_text(&unreg_auth.to_string()).await,
            "send bob unreg ws auth",
        );
        assert_eq!(
            must(
                ws_unreg.expect_closed(Duration::from_secs(3)).await,
                "ws_unreg closed"
            ),
            Some(1008)
        );

        // 5. Happy path: alice connects, gets ready, answers payRequest & invoiceRequest,
        // and dunder pays the real invoice over the dunder -> alice channel.
        let (mut alice_ws, ready) =
            connect_and_auth_ws(listen_addr, &mut alice_lnd, &alice_pubkey).await;
        assert_eq!(ready["alias"], "alice1");
        assert_eq!(ready["address"], format!("alice1@{TEST_DOMAIN}"));
        assert_eq!(ready["balanceMsat"], 0);

        // CORS preflight works on /.well-known/lnurlp/<name>.
        let preflight = must(
            http.request(
                reqwest::Method::OPTIONS,
                format!("{base_url}/.well-known/lnurlp/alice1"),
            )
            .send()
            .await,
            "OPTIONS /.well-known/lnurlp/alice1",
        );
        assert_eq!(preflight.status(), 200);
        assert_eq!(
            preflight
                .headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );

        // Step 1: Payer fetches terms from /.well-known/lnurlp/alice1.
        let payer_http = http.clone();
        let terms_url = format!("{base_url}/.well-known/lnurlp/alice1");
        let terms_task = tokio::spawn(async move { payer_http.get(terms_url).send().await });

        let pay_req = must(
            alice_ws.recv_json(Duration::from_secs(5)).await,
            "alice recv payRequest",
        );
        assert_eq!(pay_req["type"], "payRequest");
        assert_eq!(pay_req["address"], format!("alice1@{TEST_DOMAIN}"));
        let pay_req_id = must_some(pay_req["id"].as_u64(), "payRequest id");

        let metadata = format!(
            r#"[["text/plain","Pay alice1@{TEST_DOMAIN}"],["text/identifier","alice1@{TEST_DOMAIN}"]]"#
        );
        let pay_resp = json!({
            "type": "payResponse",
            "id": pay_req_id,
            "minSendableMsat": 1_000,
            "maxSendableMsat": 50_000_000,
            "metadata": metadata,
            "commentAllowed": 144,
            "payerData": {
                "name": { "mandatory": false }
            }
        });
        must(
            alice_ws.send_text(&pay_resp.to_string()).await,
            "alice send payResponse",
        );

        let terms_http_resp = must(
            must(terms_task.await, "join terms task"),
            "GET /.well-known/lnurlp/alice1",
        );
        assert_eq!(terms_http_resp.status(), 200);
        assert_eq!(
            terms_http_resp
                .headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );
        let terms_body: Value = must(terms_http_resp.json().await, "parse terms JSON");
        assert_eq!(terms_body["tag"], "payRequest");
        assert_eq!(terms_body["minSendable"], 1_000);
        assert_eq!(terms_body["maxSendable"], 50_000_000);
        assert_eq!(terms_body["metadata"], metadata);
        assert_eq!(terms_body["commentAllowed"], 144);
        assert_eq!(terms_body["payerData"]["name"]["mandatory"], false);

        let callback_full = must_some(terms_body["callback"].as_str(), "callback str").to_string();
        let expected_prefix = format!("https://{TEST_DOMAIN}/api/v1/box/pay/");
        assert!(
            callback_full.starts_with(&expected_prefix) && callback_full.ends_with("/wallet"),
            "unexpected callback URL: {callback_full}"
        );
        let callback_path = must_some(
            callback_full.strip_prefix(&format!("https://{TEST_DOMAIN}")),
            "strip callback origin",
        )
        .to_string();

        // Custodial mode always returns an LNURL error in LB2.
        let custodial_path = callback_path.replace("/wallet", "/custodial");
        let cust_resp = must(
            http.get(format!("{base_url}{custodial_path}?amount=10000000"))
                .send()
                .await,
            "GET custodial callback",
        );
        assert_eq!(cust_resp.status(), 200);
        let cust_body: Value = must(cust_resp.json().await, "parse custodial error JSON");
        assert_eq!(cust_body["status"], "ERROR");

        // Step 2: Payer calls callback with amount, comment, and payerdata.
        let amount_msat: i64 = 10_000_000; // 10,000 sat
        let payer_http = http.clone();
        let cb_url = format!(
            "{base_url}{callback_path}?amount={amount_msat}&comment=hello+alice&payerdata=%7B%22name%22%3A%22Payer%22%7D&ignored=1"
        );
        let inv_task = tokio::spawn(async move { payer_http.get(cb_url).send().await });

        let inv_req = must(
            alice_ws.recv_json(Duration::from_secs(5)).await,
            "alice recv invoiceRequest",
        );
        assert_eq!(inv_req["type"], "invoiceRequest");
        assert_eq!(inv_req["address"], format!("alice1@{TEST_DOMAIN}"));
        assert_eq!(inv_req["amountMsat"], amount_msat);
        assert_eq!(inv_req["comment"], "hello alice");
        assert_eq!(inv_req["payerData"], json!({ "name": "Payer" }));
        let inv_req_id = must_some(inv_req["id"].as_u64(), "invoiceRequest id");

        // Alice creates a real invoice on her lnd node for that exact amount and metadata hash.
        let desc_hash = openssl::sha::sha256(metadata.as_bytes()).to_vec();
        let alice_inv = must(
            alice_lnd
                .lightning()
                .add_invoice(Invoice {
                    value_msat: amount_msat,
                    description_hash: desc_hash,
                    expiry: 600,
                    ..Default::default()
                })
                .await,
            "alice AddInvoice",
        )
        .into_inner();

        let inv_resp = json!({
            "type": "invoiceResponse",
            "id": inv_req_id,
            "paymentRequest": alice_inv.payment_request,
            "successMessage": "Thanks for the sats!"
        });
        must(
            alice_ws.send_text(&inv_resp.to_string()).await,
            "alice send invoiceResponse",
        );

        let inv_http_resp = must(
            must(inv_task.await, "join invoice task"),
            "GET callback invoice",
        );
        assert_eq!(inv_http_resp.status(), 200);
        let inv_body: Value = must(inv_http_resp.json().await, "parse invoice response JSON");
        assert_eq!(inv_body["pr"], alice_inv.payment_request);
        assert_eq!(inv_body["routes"], json!([]));
        assert_eq!(
            inv_body["successAction"],
            json!({ "tag": "message", "message": "Thanks for the sats!" })
        );

        // Pay the returned invoice from Dunder's lnd node over the dunder -> alice channel.
        let mut pay_stream = must(
            dunder_lnd
                .router()
                .send_payment_v2(SendPaymentRequest {
                    payment_request: alice_inv.payment_request.clone(),
                    timeout_seconds: 20,
                    fee_limit_msat: 10_000,
                    no_inflight_updates: true,
                    ..Default::default()
                })
                .await,
            "dunder SendPaymentV2",
        )
        .into_inner();
        let payment = must_some(
            must(pay_stream.message().await, "read SendPaymentV2 result"),
            "payment update",
        );
        assert_eq!(payment.status, PaymentStatus::Succeeded as i32);

        let settled_inv = must(
            alice_lnd
                .lightning()
                .lookup_invoice(PaymentHash {
                    r_hash: alice_inv.r_hash,
                    ..Default::default()
                })
                .await,
            "alice LookupInvoice",
        )
        .into_inner();
        assert_eq!(settled_inv.amt_paid_msat, amount_msat);

        // 6. Cross-wallet isolation: bob registers and connects, cannot answer alice's question.
        let bob_reg = must(
            sign_wallet_request(
                &mut bob_lnd,
                &bob_pubkey,
                "/api/v1/box/register",
                json!({ "alias": "bob123" }),
            )
            .await,
            "sign bob register",
        );
        let resp = must(
            http.post(format!("{base_url}/api/v1/box/register"))
                .json(&bob_reg)
                .send()
                .await,
            "POST bob register",
        );
        assert_eq!(resp.status(), 200);
        let (mut bob_ws, _bob_ready) =
            connect_and_auth_ws(listen_addr, &mut bob_lnd, &bob_pubkey).await;

        let payer_http = http.clone();
        let pubkey_terms_url = format!("{base_url}/.well-known/lnurlp/{alice_pubkey}");
        let cross_task = tokio::spawn(async move { payer_http.get(pubkey_terms_url).send().await });

        let alice_q = must(
            alice_ws.recv_json(Duration::from_secs(5)).await,
            "alice recv pubkey payRequest",
        );
        let alice_q_id = must_some(alice_q["id"].as_u64(), "alice_q id");

        // Bob sends a valid payResponse carrying alice's question id -> must be dropped.
        let bob_spoof = json!({
            "type": "payResponse",
            "id": alice_q_id,
            "minSendableMsat": 999_000,
            "maxSendableMsat": 999_000,
            "metadata": r#"[["text/plain","spoofed by bob"]]"#
        });
        must(
            bob_ws.send_text(&bob_spoof.to_string()).await,
            "bob send spoofed payResponse",
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !cross_task.is_finished(),
            "bob's answer must not resolve alice's pending question"
        );

        // Alice answers her own question and the payer gets alice's metadata.
        let alice_ans = json!({
            "type": "payResponse",
            "id": alice_q_id,
            "minSendableMsat": 2_000,
            "maxSendableMsat": 20_000,
            "metadata": metadata
        });
        must(
            alice_ws.send_text(&alice_ans.to_string()).await,
            "alice send real payResponse",
        );
        let cross_resp = must(
            must(cross_task.await, "join cross task"),
            "GET /.well-known/lnurlp/<pubkey>",
        );
        assert_eq!(cross_resp.status(), 200);
        let cross_body: Value = must(cross_resp.json().await, "parse cross body");
        assert_eq!(cross_body["minSendable"], 2_000);
        assert_eq!(cross_body["metadata"], metadata);
        assert!(cross_body.get("commentAllowed").is_none());
        assert!(cross_body.get("payerData").is_none());

        // 7. Second connection for alice replaces the first, which is closed.
        let (mut alice_ws2, ready2) =
            connect_and_auth_ws(listen_addr, &mut alice_lnd, &alice_pubkey).await;
        assert_eq!(ready2["alias"], "alice1");
        assert_eq!(
            must(
                alice_ws.expect_closed(Duration::from_secs(3)).await,
                "replaced alice_ws closed"
            ),
            Some(1001)
        );
        drop(alice_ws);

        // 8a. Rule-breaking wallet answer (minSendableMsat > maxSendableMsat) never reaches payer.
        let payer_http = http.clone();
        let bad_terms_url = format!("{base_url}/.well-known/lnurlp/alice1");
        let bad_task = tokio::spawn(async move { payer_http.get(bad_terms_url).send().await });

        let bad_q = must(
            alice_ws2.recv_json(Duration::from_secs(5)).await,
            "alice_ws2 recv payRequest",
        );
        let bad_q_id = must_some(bad_q["id"].as_u64(), "bad_q id");
        let invalid_range = json!({
            "type": "payResponse",
            "id": bad_q_id,
            "minSendableMsat": 50_000,
            "maxSendableMsat": 10_000,
            "metadata": metadata
        });
        must(
            alice_ws2.send_text(&invalid_range.to_string()).await,
            "send invalid range payResponse",
        );
        assert_eq!(
            must(
                alice_ws2.expect_closed(Duration::from_secs(3)).await,
                "alice_ws2 closed after invalid range"
            ),
            Some(1008)
        );
        let bad_resp = must(
            must(bad_task.await, "join bad range task"),
            "GET bad range response",
        );
        assert_eq!(bad_resp.status(), 200);
        let bad_body: Value = must(bad_resp.json().await, "parse bad range body");
        assert_eq!(bad_body["status"], "ERROR");
        assert!(bad_body.get("minSendable").is_none());

        // 8b. Oversized wallet message (> 16 KiB) closes connection (1009) and gives payer an LNURL error.
        let (mut alice_ws3, _) =
            connect_and_auth_ws(listen_addr, &mut alice_lnd, &alice_pubkey).await;
        let payer_http = http.clone();
        let big_url = format!("{base_url}/.well-known/lnurlp/alice1");
        let big_task = tokio::spawn(async move { payer_http.get(big_url).send().await });

        let _big_q = must(
            alice_ws3.recv_json(Duration::from_secs(5)).await,
            "alice_ws3 recv payRequest",
        );
        let oversized_text = "x".repeat(17 * 1024);
        must(
            alice_ws3.send_text(&oversized_text).await,
            "send oversized frame",
        );
        assert_eq!(
            must(
                alice_ws3.expect_closed(Duration::from_secs(3)).await,
                "alice_ws3 closed on oversized frame"
            ),
            Some(1009)
        );
        let big_resp = must(
            must(big_task.await, "join oversized task"),
            "GET oversized response",
        );
        assert_eq!(big_resp.status(), 200);
        let big_body: Value = must(big_resp.json().await, "parse oversized body");
        assert_eq!(big_body["status"], "ERROR");

        // 9. With alice disconnected, both endpoints return the offline error, including the
        // callback URL obtained earlier while she was connected.
        for offline_url in [
            format!("{base_url}/.well-known/lnurlp/alice1"),
            format!("{base_url}{callback_path}?amount={amount_msat}"),
        ] {
            let resp = must(http.get(&offline_url).send().await, "GET offline endpoint");
            assert_eq!(resp.status(), 200, "url={offline_url}");
            let body: Value = must(resp.json().await, "parse offline JSON");
            assert_eq!(body["status"], "ERROR", "url={offline_url}");
            assert_eq!(body["reason"], "Wallet is offline.", "url={offline_url}");
        }

        // 10. Shutdown closes connected wallets (bob is still connected) and waits cleanly.
        let shutdown_task = tokio::spawn(async move { app.shutdown().await });
        assert_eq!(
            must(
                bob_ws.expect_closed(Duration::from_secs(5)).await,
                "bob_ws closed by shutdown"
            ),
            Some(1001)
        );
        must(must(shutdown_task.await, "join shutdown"), "app shutdown");

        // 11. Without `lightningBox`, all three new paths answer 404.
        let disabled_dir = temp_dir.path().join("disabled");
        let disabled_app = must(
            start_dunder_for_node(&cluster, "dunder", &disabled_dir).await,
            "start disabled dunder",
        );
        let disabled_url = format!("http://{}", disabled_app.listen_addr());

        for path in [
            "/api/v1/box/connect".to_string(),
            "/.well-known/lnurlp/alice1".to_string(),
            format!("{callback_path}?amount={amount_msat}"),
        ] {
            for method in [reqwest::Method::GET, reqwest::Method::OPTIONS] {
                let resp = must(
                    http.request(method.clone(), format!("{disabled_url}{path}"))
                        .send()
                        .await,
                    "request disabled path",
                );
                assert_eq!(
                    resp.status(),
                    404,
                    "expected 404 for {method} {path} when lightningBox is off"
                );
                let body: Value = must(resp.json().await, "parse 404 JSON");
                assert_eq!(body["code"], "NOT_FOUND");
            }
        }

        must(disabled_app.shutdown().await, "shutdown disabled dunder");
        cluster
    })
    .await;
}
