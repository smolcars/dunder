use std::time::Duration;

use dunder::config::{LightningBoxConfig, LightningBoxCustodialConfig};
use dunder::{App, AppError, AppHandle};
use dunder_e2e::{
    TEST_DOMAIN, TempDir, dunder_lnd_node, sign_wallet_request, start_dunder_for_node,
    wallet_lnd_node, with_cluster, write_dunder_config_with_custodial_lightning_box,
    write_dunder_config_with_lightning_box,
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
                custodial: None,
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
                    custodial: None,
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

async fn query_box_status_balance(
    http: &Client,
    base_url: &str,
    signer: &mut lnd_grpc_rust::LndClient,
    pubkey: &str,
) -> u64 {
    let req = must(
        sign_wallet_request(signer, pubkey, "/api/v1/box/status", json!({})).await,
        "sign box status",
    );
    let resp = must(
        http.post(format!("{base_url}/api/v1/box/status"))
            .json(&req)
            .send()
            .await,
        "POST /api/v1/box/status",
    );
    assert_eq!(resp.status(), 200);
    let body: Value = must(resp.json().await, "parse status JSON");
    assert_eq!(body["status"], "OK");
    assert_eq!(body["registered"], true);
    must_some(body["balanceMsat"].as_u64(), "status balanceMsat")
}

/// Pays `payment_request` and returns the final status. A channel is reported active a
/// moment before the payer's lnd will send over it; a payment made in between fails with
/// "insufficient balance" before any HTLC is tried. Only that failure is tried again.
async fn send_payment_to_completion(
    payer_lnd: &mut lnd_grpc_rust::LndClient,
    payment_request: &str,
) -> i32 {
    use lnd_grpc_rust::lnrpc::PaymentFailureReason;
    use lnd_grpc_rust::lnrpc::payment::PaymentStatus;
    use lnd_grpc_rust::routerrpc::SendPaymentRequest;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let mut stream = must(
            payer_lnd
                .router()
                .send_payment_v2(SendPaymentRequest {
                    payment_request: payment_request.to_string(),
                    timeout_seconds: 30,
                    fee_limit_msat: 10_000,
                    no_inflight_updates: true,
                    ..Default::default()
                })
                .await,
            "payer SendPaymentV2",
        )
        .into_inner();
        let payment = must_some(
            must(stream.message().await, "read SendPaymentV2 final status"),
            "final payment message",
        );
        let channel_not_ready = payment.status == PaymentStatus::Failed as i32
            && payment.failure_reason
                == PaymentFailureReason::FailureReasonInsufficientBalance as i32
            && payment.htlcs.is_empty();
        if !channel_not_ready || tokio::time::Instant::now() >= deadline {
            return payment.status;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn wait_for_status_balance(
    http: &Client,
    base_url: &str,
    signer: &mut lnd_grpc_rust::LndClient,
    pubkey: &str,
    expected_msat: u64,
    timeout: Duration,
) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let bal = query_box_status_balance(http, base_url, signer, pubkey).await;
        if bal == expected_msat {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for balanceMsat={expected_msat}, last saw {bal}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn box_payment_count(app: &AppHandle) -> i64 {
    must(
        app.db()
            .call(|conn| {
                let count: i64 =
                    conn.query_row("SELECT COUNT(*) FROM box_payment", [], |row| row.get(0))?;
                Ok(count)
            })
            .await,
        "count box_payment",
    )
}

/// Runs the Lightning Box LB3 custodial receiving scenario on real lnd nodes:
/// - Dunder runs on a macaroon baked from both permission files (`AddInvoice` included).
/// - Offline wallet receives a custodial payment, credited once final, reflected in `status`
///   and WebSocket `ready`.
/// - Live WebSocket `balance` push when a payment becomes credited while connected.
/// - Restart: an invoice paid while Dunder is stopped is credited exactly once across two
///   additional worker passes.
/// - Bad cases: amount above `maxPaymentSat`, amount over `maxBalanceSat`, unpaid-invoice cap,
///   custodial callback refused while wallet connected, unpaid invoice moving to `expired`
///   without adding to balance, and startup refused with Lightning Box off while a balance exists.
#[tokio::test]
async fn lightning_box_custodial_receiving_restart_and_limits() {
    use dunder::lightning_box::LightningBoxTimings;
    use lnd_grpc_rust::invoicesrpc::CancelInvoiceMsg;
    use lnd_grpc_rust::lnrpc::payment::PaymentStatus;
    use lnd_grpc_rust::lnrpc::{PayReqString, PaymentHash};

    let nodes = [
        dunder_lnd_node("dunder"),
        wallet_lnd_node("alice"),
        wallet_lnd_node("payer"),
    ];

    with_cluster(nodes, |cluster| async move {
        let temp_dir = must(TempDir::new("lightning-box-custodial"), "create temp dir");

        must(
            cluster.fund_nodes_with_amount(["dunder", "payer"], 0.1).await,
            "fund dunder and payer",
        );
        must(
            cluster.open_channel_with_amount("dunder", "alice", 100_000).await,
            "open dunder -> alice channel",
        );
        must(
            cluster.open_channel_with_amount("payer", "dunder", 200_000).await,
            "open payer -> dunder channel",
        );

        let alice_pubkey = must_some(cluster.node("alice"), "alice node")
            .lnd()
            .public_key
            .clone();

        let clients = must(cluster.connect_nodes().await, "connect lnd clients");
        let mut dunder_lnd = must_some(clients.get_cloned("dunder"), "dunder client");
        let mut alice_lnd = must_some(clients.get_cloned("alice"), "alice client");
        let mut payer_lnd = must_some(clients.get_cloned("payer"), "payer client");

        let http = must(
            Client::builder().timeout(Duration::from_secs(20)).build(),
            "build reqwest client",
        );

        // maxPaymentSat = 20 (20_000 msat), maxBalanceSat = 35 (35_000 msat),
        // maxUnpaidInvoicesPerUser = 2.
        let lb_config = LightningBoxConfig {
            enabled: true,
            domain: None,
            reserved_aliases: vec![],
            max_connections: 100,
            custodial: Some(LightningBoxCustodialConfig {
                enabled: true,
                withdrawals_enabled: true,
                max_payment_sat: 20,
                max_balance_sat: 35,
                max_total_balance_sat: 100,
                max_unpaid_invoices_per_user: 2,
                invoices_per_ip_per_minute: 30,
                invoice_expiry_secs: 60,
            }),
        };

        let (config, _config_path) = must(
            write_dunder_config_with_custodial_lightning_box(
                &cluster,
                "dunder",
                temp_dir.path(),
                lb_config,
            )
            .await,
            "write custodial dunder config",
        );

        let box_timings = LightningBoxTimings {
            custodial_poll_interval: Duration::from_millis(100),
            ..LightningBoxTimings::default()
        };
        let app = must(
            App::start_with_box_timings(config.clone(), box_timings).await,
            "start dunder with custodial lightningBox",
        );
        let listen_addr = app.listen_addr();
        let base_url = format!("http://{listen_addr}");

        // Register alice (she stays offline).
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
        let reg_resp = must(
            http.post(format!("{base_url}/api/v1/box/register"))
                .json(&alice_reg)
                .send()
                .await,
            "POST /api/v1/box/register",
        );
        assert_eq!(reg_resp.status(), 200);
        assert_eq!(
            query_box_status_balance(&http, &base_url, &mut alice_lnd, &alice_pubkey).await,
            0
        );

        // 1. Offline wallet: payer fetches terms and gets Dunder's custodial terms.
        let terms_resp = must(
            http.get(format!("{base_url}/.well-known/lnurlp/alice1"))
                .send()
                .await,
            "GET custodial terms",
        );
        assert_eq!(terms_resp.status(), 200);
        assert_eq!(
            terms_resp
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let terms: Value = must(terms_resp.json().await, "parse custodial terms JSON");
        let expected_address = format!("alice1@{TEST_DOMAIN}");
        let expected_meta = format!(
            r#"[["text/plain","Payment to {expected_address}"],["text/identifier","{expected_address}"]]"#
        );
        assert_eq!(terms["tag"], "payRequest");
        assert_eq!(terms["minSendable"], 1_000);
        assert_eq!(terms["maxSendable"], 20_000);
        assert_eq!(terms["commentAllowed"], 144);
        assert_eq!(terms["metadata"], expected_meta);
        assert!(terms.get("payerData").is_none());

        let callback_full = must_some(terms["callback"].as_str(), "callback str").to_string();
        assert!(
            callback_full.ends_with("/custodial"),
            "expected custodial callback, got {callback_full}"
        );
        let callback_path = must_some(
            callback_full.strip_prefix(&format!("https://{TEST_DOMAIN}")),
            "strip callback origin",
        )
        .to_string();

        // 2. Bad case: amount above maxPaymentSat (20_000 msat) or below 1_000 msat is refused
        // and creates nothing.
        for bad_amt in [999u64, 20_001] {
            let resp = must(
                http.get(format!("{base_url}{callback_path}?amount={bad_amt}"))
                    .send()
                    .await,
                "GET out-of-range custodial invoice",
            );
            assert_eq!(resp.status(), 200);
            assert_eq!(
                resp.headers()
                    .get("cache-control")
                    .and_then(|v| v.to_str().ok()),
                Some("no-store")
            );
            let body: Value = must(resp.json().await, "parse out-of-range error");
            assert_eq!(body["status"], "ERROR", "amount={bad_amt}");
        }
        assert_eq!(box_payment_count(&app).await, 0);

        // 3. Correct case: payer gets a 15_000 msat custodial invoice and pays it; balance
        // becomes 15_000 once final, and WebSocket `ready` carries 15_000.
        let inv1_resp = must(
            http.get(format!(
                "{base_url}{callback_path}?amount=15000&comment=coffee&payerdata=%7B%7D"
            ))
            .send()
            .await,
            "GET custodial invoice 1",
        );
        assert_eq!(inv1_resp.status(), 200);
        assert_eq!(
            inv1_resp
                .headers()
                .get("cache-control")
                .and_then(|v| v.to_str().ok()),
            Some("no-store")
        );
        let inv1_body: Value = must(inv1_resp.json().await, "parse custodial invoice 1");
        let pr1 = must_some(inv1_body["pr"].as_str(), "pr1").to_string();
        assert_eq!(inv1_body["routes"], json!([]));

        // Verify description hash matches metadata and lnd's invoice record has memo `lightning-box <pubkey>`.
        let decoded1 = must(
            dunder_lnd
                .lightning()
                .decode_pay_req(PayReqString {
                    pay_req: pr1.clone(),
                })
                .await,
            "decode pr1",
        )
        .into_inner();
        let expected_desc_hash_hex =
            dunder::hex::encode(&openssl::sha::sha256(expected_meta.as_bytes()));
        assert_eq!(decoded1.description_hash, expected_desc_hash_hex);
        assert_eq!(decoded1.num_msat, 15_000);
        let r_hash1 = must(dunder::hex::decode(&decoded1.payment_hash), "decode r_hash1");
        let lnd_inv1 = must(
            dunder_lnd
                .lightning()
                .lookup_invoice(PaymentHash {
                    r_hash: r_hash1,
                    ..Default::default()
                })
                .await,
            "lookup lnd_inv1",
        )
        .into_inner();
        assert_eq!(lnd_inv1.memo, format!("lightning-box {alice_pubkey}"));

        let pay_status1 = send_payment_to_completion(&mut payer_lnd, &pr1).await;
        assert_eq!(pay_status1, PaymentStatus::Succeeded as i32);

        wait_for_status_balance(
            &http,
            &base_url,
            &mut alice_lnd,
            &alice_pubkey,
            15_000,
            Duration::from_secs(10),
        )
        .await;

        // Alice connects via WebSocket -> `ready` carries the credited balance (15_000).
        let (alice_ws, ready) =
            connect_and_auth_ws(listen_addr, &mut alice_lnd, &alice_pubkey).await;
        assert_eq!(ready["balanceMsat"], 15_000);

        // 4. Bad case: while Alice is connected, the custodial callback is refused and creates nothing.
        let online_cb_resp = must(
            http.get(format!("{base_url}{callback_path}?amount=5000"))
                .send()
                .await,
            "GET custodial callback while online",
        );
        assert_eq!(online_cb_resp.status(), 200);
        let online_cb_body: Value = must(online_cb_resp.json().await, "parse online cb error");
        assert_eq!(online_cb_body["status"], "ERROR");
        assert_eq!(box_payment_count(&app).await, 1);

        // Disconnect Alice so she is offline again.
        drop(alice_ws);
        let offline_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let t = must(
                http.get(format!("{base_url}/.well-known/lnurlp/alice1"))
                    .send()
                    .await,
                "poll terms after disconnect",
            );
            let b: Value = must(t.json().await, "parse terms after disconnect");
            if b["callback"]
                .as_str()
                .is_some_and(|c| c.ends_with("/custodial"))
            {
                assert_eq!(b["maxSendable"], 20_000);
                break;
            }
            assert!(
                tokio::time::Instant::now() < offline_deadline,
                "timed out waiting for alice disconnect to take effect"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // 5. Limits: unpaid invoice #1 (10_000 msat) leaves 10_000 msat room under maxBalanceSat (35_000).
        let inv2_resp = must(
            http.get(format!("{base_url}{callback_path}?amount=10000"))
                .send()
                .await,
            "GET custodial invoice 2",
        );
        let inv2_body: Value = must(inv2_resp.json().await, "parse inv2 JSON");
        let pr2 = must_some(inv2_body["pr"].as_str(), "pr2").to_string();

        // Terms now reflect the remaining 10_000 msat room under maxBalanceSat.
        let terms_after_inv2: Value = must(
            must(
                http.get(format!("{base_url}/.well-known/lnurlp/alice1"))
                    .send()
                    .await,
                "GET terms after inv2",
            )
            .json()
            .await,
            "parse terms after inv2",
        );
        assert_eq!(terms_after_inv2["maxSendable"], 10_000);

        // Bad case: 10_001 msat (within maxPaymentSat 20_000, but over maxBalanceSat 35_000) is refused.
        let over_bal: Value = must(
            must(
                http.get(format!("{base_url}{callback_path}?amount=10001"))
                    .send()
                    .await,
                "GET over maxBalanceSat",
            )
            .json()
            .await,
            "parse over maxBalanceSat",
        );
        assert_eq!(over_bal["status"], "ERROR");
        assert_eq!(box_payment_count(&app).await, 2);

        // Unpaid invoice #2 (5_000 msat) hits maxUnpaidInvoicesPerUser = 2.
        let inv3_body: Value = must(
            must(
                http.get(format!("{base_url}{callback_path}?amount=5000"))
                    .send()
                    .await,
                "GET custodial invoice 3",
            )
            .json()
            .await,
            "parse inv3 JSON",
        );
        let pr3 = must_some(inv3_body["pr"].as_str(), "pr3").to_string();

        // Bad case: 3rd unpaid invoice is refused by the unpaid cap (even though 5_000 msat room remains).
        let cap_resp: Value = must(
            must(
                http.get(format!("{base_url}{callback_path}?amount=2000"))
                    .send()
                    .await,
                "GET 3rd unpaid invoice",
            )
            .json()
            .await,
            "parse unpaid cap error",
        );
        assert_eq!(cap_resp["status"], "ERROR");
        assert_eq!(box_payment_count(&app).await, 3);

        // 6. Bad case: unpaid invoice #2 (pr3) expires (cancelled on lnd) -> moves to `expired`
        // and adds nothing to balance.
        let decoded3 = must(
            dunder_lnd
                .lightning()
                .decode_pay_req(PayReqString { pay_req: pr3 })
                .await,
            "decode pr3",
        )
        .into_inner();
        let r_hash3 = must(dunder::hex::decode(&decoded3.payment_hash), "decode r_hash3");
        must(
            dunder_lnd
                .invoices()
                .cancel_invoice(CancelInvoiceMsg {
                    payment_hash: r_hash3,
                })
                .await,
            "cancel pr3 on lnd",
        );

        let exp_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let hash3_hex = decoded3.payment_hash.clone();
        loop {
            let h = hash3_hex.clone();
            let state: String = must(
                app.db()
                    .call(move |conn| {
                        let s: String = conn.query_row(
                            "SELECT state FROM box_payment WHERE payment_hash = ?1",
                            [h],
                            |row| row.get(0),
                        )?;
                        Ok(s)
                    })
                    .await,
                "read pr3 state",
            );
            if state == "expired" {
                break;
            }
            assert!(
                tokio::time::Instant::now() < exp_deadline,
                "timed out waiting for pr3 to move to expired, last state={state}"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(
            query_box_status_balance(&http, &base_url, &mut alice_lnd, &alice_pubkey).await,
            15_000
        );
        // Dunder deletes its expired invoice from lnd, so that public invoice requests do
        // not fill lnd's database.
        let gone_deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        let hash3: [u8; 32] = must_some(
            must(dunder::hex::decode(&hash3_hex), "decode hash3")
                .try_into()
                .ok(),
            "hash3 length",
        );
        loop {
            let found = must(app.lnd().lookup_invoice(&hash3).await, "look up invoice 3");
            if found == dunder::lnd::InvoiceLookup::NotFound {
                break;
            }
            assert!(
                tokio::time::Instant::now() < gone_deadline,
                "the cancelled custodial invoice is still in lnd"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // Create one more small invoice (5_000 msat) while offline so we can also test live
        // WebSocket `balance` push after the restart!
        let inv4_body: Value = must(
            must(
                http.get(format!("{base_url}{callback_path}?amount=5000"))
                    .send()
                    .await,
                "GET custodial invoice 4",
            )
            .json()
            .await,
            "parse inv4 JSON",
        );
        let pr4 = must_some(inv4_body["pr"].as_str(), "pr4").to_string();

        // 7. Restart case: stop Dunder, pay pr2 (10_000 msat) while Dunder is stopped,
        // restart Dunder, verify credited once (25_000) and unchanged after two extra passes.
        must(app.shutdown().await, "shutdown dunder before restart");

        let pay_status2 = send_payment_to_completion(&mut payer_lnd, &pr2).await;
        assert_eq!(pay_status2, PaymentStatus::Succeeded as i32);

        let restarted_app = must(
            App::start_with_box_timings(config.clone(), box_timings).await,
            "restart dunder",
        );
        let restarted_addr = restarted_app.listen_addr();
        let restarted_url = format!("http://{restarted_addr}");

        wait_for_status_balance(
            &http,
            &restarted_url,
            &mut alice_lnd,
            &alice_pubkey,
            25_000,
            Duration::from_secs(10),
        )
        .await;

        // Run two additional worker passes and verify the balance does not change.
        for _ in 0..2 {
            let before = restarted_app.box_payment_passes();
            let pass_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
            while restarted_app.box_payment_passes() <= before {
                assert!(
                    tokio::time::Instant::now() < pass_deadline,
                    "timed out waiting for extra box_payment worker pass"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        assert_eq!(
            query_box_status_balance(&http, &restarted_url, &mut alice_lnd, &alice_pubkey).await,
            25_000
        );

        // Live WebSocket `balance` push: Alice connects (ready = 25_000), payer pays pr4
        // (5_000 msat), and Alice receives `{"type":"balance","balanceMsat":30000}`.
        let (mut alice_ws2, ready2) =
            connect_and_auth_ws(restarted_addr, &mut alice_lnd, &alice_pubkey).await;
        assert_eq!(ready2["balanceMsat"], 25_000);
        let pay_status4 = send_payment_to_completion(&mut payer_lnd, &pr4).await;
        assert_eq!(pay_status4, PaymentStatus::Succeeded as i32);
        let balance_msg = must(
            alice_ws2.recv_json(Duration::from_secs(10)).await,
            "alice recv live balance push",
        );
        assert_eq!(balance_msg["type"], "balance");
        assert_eq!(balance_msg["balanceMsat"], 30_000);
        drop(alice_ws2);

        must(restarted_app.shutdown().await, "shutdown restarted dunder");

        // 8. Bad case: starting Dunder with Lightning Box switched off (section absent or
        // enabled=false) on the database holding Alice's balance must be refused.
        let mut absent_lb = config.clone();
        absent_lb.lightning_box = None;
        match App::start(absent_lb).await {
            Err(AppError::LightningBoxDisabledWithCustodialState {
                total_balance_msat,
                unfinished_payments,
                unfinished_withdrawals,
            }) => {
                assert_eq!(total_balance_msat, 30_000);
                assert_eq!(unfinished_payments, 0);
                assert_eq!(unfinished_withdrawals, 0);
            }
            other => panic!("expected startup refusal when lightningBox absent, got {other:?}"),
        }

        let mut disabled_lb = config;
        if let Some(ref mut lb) = disabled_lb.lightning_box {
            lb.enabled = false;
        }
        match App::start(disabled_lb).await {
            Err(err @ AppError::LightningBoxDisabledWithCustodialState { .. }) => {
                let msg = err.to_string();
                assert!(
                    msg.contains("lightningBox.enabled"),
                    "startup error should name switch, got: {msg}"
                );
            }
            other => panic!("expected startup refusal when lightningBox.enabled=false, got {other:?}"),
        }

        cluster
    })
    .await;
}
