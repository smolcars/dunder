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

async fn query_box_status(
    http: &Client,
    base_url: &str,
    signer: &mut lnd_grpc_rust::LndClient,
    pubkey: &str,
) -> Value {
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
    body
}

async fn register_box_user(
    http: &Client,
    base_url: &str,
    signer: &mut lnd_grpc_rust::LndClient,
    pubkey: &str,
    alias: &str,
) {
    let req = must(
        sign_wallet_request(
            signer,
            pubkey,
            "/api/v1/box/register",
            json!({ "alias": alias }),
        )
        .await,
        "sign box register",
    );
    let resp = must(
        http.post(format!("{base_url}/api/v1/box/register"))
            .json(&req)
            .send()
            .await,
        "POST /api/v1/box/register",
    );
    assert_eq!(resp.status(), 200);
}

async fn credit_custodial_balance(
    http: &Client,
    base_url: &str,
    payer_lnd: &mut lnd_grpc_rust::LndClient,
    wallet_lnd: &mut lnd_grpc_rust::LndClient,
    wallet_pubkey: &str,
    alias: &str,
    amount_msat: u64,
) {
    use lnd_grpc_rust::lnrpc::payment::PaymentStatus;

    let terms_resp = must(
        http.get(format!("{base_url}/.well-known/lnurlp/{alias}"))
            .send()
            .await,
        "GET custodial terms",
    );
    assert_eq!(terms_resp.status(), 200);
    let terms: Value = must(terms_resp.json().await, "parse custodial terms");
    let callback_full = must_some(terms["callback"].as_str(), "callback str");
    assert!(
        callback_full.ends_with("/custodial"),
        "expected custodial callback, got {callback_full}"
    );
    let callback_path = must_some(
        callback_full.strip_prefix(&format!("https://{TEST_DOMAIN}")),
        "strip callback origin",
    );

    let inv_resp = must(
        http.get(format!("{base_url}{callback_path}?amount={amount_msat}"))
            .send()
            .await,
        "GET custodial invoice",
    );
    assert_eq!(inv_resp.status(), 200);
    let inv_body: Value = must(inv_resp.json().await, "parse custodial invoice");
    let pr = must_some(inv_body["pr"].as_str(), "custodial pr");

    let pay_status = send_payment_to_completion(payer_lnd, pr).await;
    assert_eq!(pay_status, PaymentStatus::Succeeded as i32);

    wait_for_status_balance(
        http,
        base_url,
        wallet_lnd,
        wallet_pubkey,
        amount_msat,
        Duration::from_secs(10),
    )
    .await;
}

async fn add_wallet_invoice(
    wallet_lnd: &mut lnd_grpc_rust::LndClient,
    amount_msat: i64,
    expiry_secs: i64,
    cltv_expiry: u64,
) -> (String, Vec<u8>) {
    use lnd_grpc_rust::lnrpc::Invoice;

    let resp = must(
        wallet_lnd
            .lightning()
            .add_invoice(Invoice {
                value_msat: amount_msat,
                expiry: expiry_secs,
                cltv_expiry,
                ..Default::default()
            })
            .await,
        "wallet AddInvoice",
    )
    .into_inner();
    (resp.payment_request, resp.r_hash)
}

async fn add_wallet_hold_invoice(
    wallet_lnd: &mut lnd_grpc_rust::LndClient,
    amount_msat: i64,
    expiry_secs: i64,
    cltv_expiry: u64,
) -> ([u8; 32], [u8; 32], String) {
    use lnd_grpc_rust::invoicesrpc::AddHoldInvoiceRequest;

    let preimage = must(dunder::random::random_bytes::<32>(), "generate preimage");
    let hash = openssl::sha::sha256(&preimage);
    let resp = must(
        wallet_lnd
            .invoices()
            .add_hold_invoice(AddHoldInvoiceRequest {
                hash: hash.to_vec(),
                value_msat: amount_msat,
                expiry: expiry_secs,
                cltv_expiry,
                ..Default::default()
            })
            .await,
        "wallet AddHoldInvoice",
    )
    .into_inner();
    (preimage, hash, resp.payment_request)
}

async fn post_withdraw(
    http: &Client,
    base_url: &str,
    signer: &mut lnd_grpc_rust::LndClient,
    pubkey: &str,
    payment_request: &str,
) -> (u16, Value) {
    let req = must(
        sign_wallet_request(
            signer,
            pubkey,
            "/api/v1/box/withdraw",
            json!({ "paymentRequest": payment_request }),
        )
        .await,
        "sign box withdraw",
    );
    let resp = must(
        http.post(format!("{base_url}/api/v1/box/withdraw"))
            .json(&req)
            .send()
            .await,
        "POST /api/v1/box/withdraw",
    );
    let status = resp.status().as_u16();
    let body: Value = must(resp.json().await, "parse withdraw JSON");
    (status, body)
}

async fn wait_for_withdrawal_state(
    app: &AppHandle,
    withdrawal_id: i64,
    expected_state: &str,
    timeout: Duration,
) -> (String, Option<i64>) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let (state, unknown_since): (String, Option<i64>) = must(
            app.db()
                .call(move |conn| {
                    let row = conn.query_row(
                        "SELECT state, unknown_since FROM box_withdrawal WHERE id = ?1",
                        [withdrawal_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )?;
                    Ok(row)
                })
                .await,
            "query box_withdrawal state",
        );
        if state == expected_state {
            return (state, unknown_since);
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for withdrawal {withdrawal_id} to reach {expected_state}, last saw {state}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_invoice_state(
    wallet_lnd: &mut lnd_grpc_rust::LndClient,
    r_hash: &[u8],
    expected_state: i32,
    timeout: Duration,
) -> i64 {
    use lnd_grpc_rust::lnrpc::PaymentHash;

    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let inv = must(
            wallet_lnd
                .lightning()
                .lookup_invoice(PaymentHash {
                    r_hash: r_hash.to_vec(),
                    ..Default::default()
                })
                .await,
            "wallet LookupInvoice",
        )
        .into_inner();
        if inv.state == expected_state {
            return inv.amt_paid_msat;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for invoice state {expected_state}, last saw {}",
            inv.state
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

struct WithdrawScenarioCtx<'a> {
    cluster: &'a dunder_e2e::TestCluster,
    http: &'a Client,
    dunder_lnd: &'a mut lnd_grpc_rust::LndClient,
    alice_lnd: &'a mut lnd_grpc_rust::LndClient,
    payer_lnd: &'a mut lnd_grpc_rust::LndClient,
    alice_pubkey: &'a str,
    fast_timings: dunder::lightning_box::LightningBoxTimings,
}

fn custodial_lb_config(enabled: bool, withdrawals_enabled: bool) -> LightningBoxConfig {
    LightningBoxConfig {
        enabled: true,
        domain: None,
        reserved_aliases: vec![],
        max_connections: 100,
        custodial: Some(LightningBoxCustodialConfig {
            enabled,
            withdrawals_enabled,
            max_payment_sat: 50,
            max_balance_sat: 100,
            max_total_balance_sat: 200,
            max_unpaid_invoices_per_user: 10,
            invoices_per_ip_per_minute: 60,
            invoice_expiry_secs: 600,
        }),
    }
}

async fn run_withdraw_scenario_1(ctx: &mut WithdrawScenarioCtx<'_>, dir: &std::path::Path) {
    use lnd_grpc_rust::invoicesrpc::SettleInvoiceMsg;
    use lnd_grpc_rust::lnrpc::invoice::InvoiceState;
    use lnd_grpc_rust::lnrpc::payment::PaymentStatus;

    let (s1_config, _) = must(
        write_dunder_config_with_custodial_lightning_box(
            ctx.cluster,
            "dunder",
            dir,
            custodial_lb_config(true, true),
        )
        .await,
        "write s1 config",
    );
    let app1 = must(
        App::start_with_box_timings(s1_config.clone(), ctx.fast_timings).await,
        "start s1 dunder",
    );
    let s1_addr = app1.listen_addr();
    let s1_url = format!("http://{s1_addr}");

    register_box_user(ctx.http, &s1_url, ctx.alice_lnd, ctx.alice_pubkey, "alice1").await;
    credit_custodial_balance(
        ctx.http,
        &s1_url,
        ctx.payer_lnd,
        ctx.alice_lnd,
        ctx.alice_pubkey,
        "alice1",
        40_000,
    )
    .await;

    let status_before = query_box_status(ctx.http, &s1_url, ctx.alice_lnd, ctx.alice_pubkey).await;
    assert_eq!(status_before["balanceMsat"], 40_000);
    assert!(status_before["latestWithdrawal"].is_null());

    // Connect Alice over WebSocket to verify live `balance` push on withdrawal completion.
    let (mut alice_ws, ready) = connect_and_auth_ws(s1_addr, ctx.alice_lnd, ctx.alice_pubkey).await;
    assert_eq!(ready["balanceMsat"], 40_000);

    // Partial withdrawal of 15_000 msat.
    let (w1_pr, w1_hash) = add_wallet_invoice(ctx.alice_lnd, 15_000, 600, 40).await;
    let (code, body) =
        post_withdraw(ctx.http, &s1_url, ctx.alice_lnd, ctx.alice_pubkey, &w1_pr).await;
    assert_eq!(code, 200, "w1 body={body}");
    assert_eq!(body["status"], "OK");
    let w1_id = must_some(body["withdrawal"]["id"].as_i64(), "w1 id");
    assert_eq!(body["withdrawal"]["amountMsat"], 15_000);
    assert_eq!(body["withdrawal"]["state"], "reserved");

    // Wait for live WebSocket balance update (25_000 msat) and paid state.
    let bal_msg = must(
        alice_ws.recv_json(Duration::from_secs(10)).await,
        "alice ws balance push after w1 paid",
    );
    assert_eq!(bal_msg["type"], "balance");
    assert_eq!(bal_msg["balanceMsat"], 25_000);
    drop(alice_ws);

    wait_for_withdrawal_state(&app1, w1_id, "paid", Duration::from_secs(10)).await;
    let amt_received = wait_for_invoice_state(
        ctx.alice_lnd,
        &w1_hash,
        InvoiceState::Settled as i32,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(amt_received, 15_000);

    let status_after = query_box_status(ctx.http, &s1_url, ctx.alice_lnd, ctx.alice_pubkey).await;
    assert_eq!(status_after["balanceMsat"], 25_000);
    assert_eq!(status_after["latestWithdrawal"]["id"], w1_id);
    assert_eq!(status_after["latestWithdrawal"]["amountMsat"], 15_000);
    assert_eq!(status_after["latestWithdrawal"]["state"], "paid");
    assert!(status_after["latestWithdrawal"]["failure"].is_null());

    // Refusal 1a: invoice whose destination is another node (`payer`).
    let (other_pr, _) = add_wallet_invoice(ctx.payer_lnd, 5_000, 600, 40).await;
    let (code, body) = post_withdraw(
        ctx.http,
        &s1_url,
        ctx.alice_lnd,
        ctx.alice_pubkey,
        &other_pr,
    )
    .await;
    assert_eq!(code, 400, "wrong destination body={body}");
    assert_eq!(body["code"], "WRONG_DESTINATION");

    // Refusal 1b: amount over remaining balance (25_001 > 25_000).
    let (over_pr, _) = add_wallet_invoice(ctx.alice_lnd, 25_001, 600, 40).await;
    let (code, body) =
        post_withdraw(ctx.http, &s1_url, ctx.alice_lnd, ctx.alice_pubkey, &over_pr).await;
    assert_eq!(code, 400, "over balance body={body}");
    assert_eq!(body["code"], "EXCEEDS_BALANCE");

    // Refusal 1c: same invoice a second time.
    let (code, body) =
        post_withdraw(ctx.http, &s1_url, ctx.alice_lnd, ctx.alice_pubkey, &w1_pr).await;
    assert_eq!(code, 409, "duplicate invoice body={body}");
    assert_eq!(body["code"], "DUPLICATE_PAYMENT_HASH");

    // Refusal 1d: invoice Dunder's node already paid by hand.
    let (hand_pr, _) = add_wallet_invoice(ctx.alice_lnd, 2_000, 600, 40).await;
    assert_eq!(
        send_payment_to_completion(ctx.dunder_lnd, &hand_pr).await,
        PaymentStatus::Succeeded as i32
    );
    let (code, body) =
        post_withdraw(ctx.http, &s1_url, ctx.alice_lnd, ctx.alice_pubkey, &hand_pr).await;
    assert_eq!(code, 409, "already paid by hand body={body}");
    assert_eq!(body["code"], "PAYMENT_HASH_ALREADY_USED");

    // Refusal 1e: second withdrawal while the first is in progress (held with a hold invoice).
    let (hold1_preimage, hold1_hash, hold1_pr) =
        add_wallet_hold_invoice(ctx.alice_lnd, 10_000, 600, 40).await;
    let (code, body) = post_withdraw(
        ctx.http,
        &s1_url,
        ctx.alice_lnd,
        ctx.alice_pubkey,
        &hold1_pr,
    )
    .await;
    assert_eq!(code, 200, "hold1 withdraw body={body}");
    let hold1_id = must_some(body["withdrawal"]["id"].as_i64(), "hold1 id");

    wait_for_invoice_state(
        ctx.alice_lnd,
        &hold1_hash,
        InvoiceState::Accepted as i32,
        Duration::from_secs(10),
    )
    .await;
    wait_for_withdrawal_state(&app1, hold1_id, "sent", Duration::from_secs(5)).await;

    let (second_pr, _) = add_wallet_invoice(ctx.alice_lnd, 5_000, 600, 40).await;
    let (code, body) = post_withdraw(
        ctx.http,
        &s1_url,
        ctx.alice_lnd,
        ctx.alice_pubkey,
        &second_pr,
    )
    .await;
    assert_eq!(code, 409, "second in-progress body={body}");
    assert_eq!(body["code"], "WITHDRAWAL_IN_PROGRESS");

    // Settle the hold invoice so hold1 finishes cleanly.
    must(
        ctx.alice_lnd
            .invoices()
            .settle_invoice(SettleInvoiceMsg {
                preimage: hold1_preimage.to_vec(),
            })
            .await,
        "settle hold1",
    );
    wait_for_withdrawal_state(&app1, hold1_id, "paid", Duration::from_secs(10)).await;
    assert_eq!(
        query_box_status_balance(ctx.http, &s1_url, ctx.alice_lnd, ctx.alice_pubkey).await,
        15_000
    );

    must(app1.shutdown().await, "shutdown s1");

    // Verify balances stay withdrawable when `custodial.enabled` is false (and
    // `withdrawalsEnabled` is true).
    let mut s1_custodial_off = s1_config.clone();
    if let Some(ref mut lb) = s1_custodial_off.lightning_box
        && let Some(ref mut c) = lb.custodial
    {
        c.enabled = false;
    }
    let app1_custodial_off = must(
        App::start_with_box_timings(s1_custodial_off, ctx.fast_timings).await,
        "start s1 with custodial.enabled=false",
    );
    let s1_custodial_off_url = format!("http://{}", app1_custodial_off.listen_addr());
    let (code, body) = post_withdraw(
        ctx.http,
        &s1_custodial_off_url,
        ctx.alice_lnd,
        ctx.alice_pubkey,
        &second_pr,
    )
    .await;
    assert_eq!(
        code, 200,
        "withdraw with custodial.enabled=false body={body}"
    );
    let w_off_id = must_some(body["withdrawal"]["id"].as_i64(), "w_off id");
    wait_for_withdrawal_state(
        &app1_custodial_off,
        w_off_id,
        "paid",
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(
        query_box_status_balance(
            ctx.http,
            &s1_custodial_off_url,
            ctx.alice_lnd,
            ctx.alice_pubkey,
        )
        .await,
        10_000
    );
    must(
        app1_custodial_off.shutdown().await,
        "shutdown s1 custodial off",
    );

    // Refusal 1f: with `withdrawalsEnabled: false`.
    let mut s1_disabled_withdrawals = s1_config;
    if let Some(ref mut lb) = s1_disabled_withdrawals.lightning_box
        && let Some(ref mut c) = lb.custodial
    {
        c.withdrawals_enabled = false;
    }
    let app1_disabled = must(
        App::start_with_box_timings(s1_disabled_withdrawals, ctx.fast_timings).await,
        "start s1 with withdrawalsEnabled=false",
    );
    let s1_disabled_url = format!("http://{}", app1_disabled.listen_addr());
    let (third_pr, _) = add_wallet_invoice(ctx.alice_lnd, 5_000, 600, 40).await;
    let (code, body) = post_withdraw(
        ctx.http,
        &s1_disabled_url,
        ctx.alice_lnd,
        ctx.alice_pubkey,
        &third_pr,
    )
    .await;
    assert_eq!(code, 503, "withdrawalsEnabled=false body={body}");
    assert_eq!(body["code"], "WITHDRAWALS_DISABLED");
    must(app1_disabled.shutdown().await, "shutdown s1 disabled");
}

async fn run_withdraw_scenario_2(ctx: &mut WithdrawScenarioCtx<'_>, dir: &std::path::Path) {
    use lnd_grpc_rust::invoicesrpc::SettleInvoiceMsg;
    use lnd_grpc_rust::lnrpc::ListPaymentsRequest;
    use lnd_grpc_rust::lnrpc::invoice::InvoiceState;
    use lnd_grpc_rust::lnrpc::payment::PaymentStatus;

    let (s2_config, _) = must(
        write_dunder_config_with_custodial_lightning_box(
            ctx.cluster,
            "dunder",
            dir,
            custodial_lb_config(true, true),
        )
        .await,
        "write s2 config",
    );
    let app2 = must(
        App::start_with_box_timings(s2_config.clone(), ctx.fast_timings).await,
        "start s2 dunder",
    );
    let s2_url = format!("http://{}", app2.listen_addr());

    register_box_user(ctx.http, &s2_url, ctx.alice_lnd, ctx.alice_pubkey, "alice1").await;
    credit_custodial_balance(
        ctx.http,
        &s2_url,
        ctx.payer_lnd,
        ctx.alice_lnd,
        ctx.alice_pubkey,
        "alice1",
        20_000,
    )
    .await;

    let (hold2_preimage, hold2_hash, hold2_pr) =
        add_wallet_hold_invoice(ctx.alice_lnd, 20_000, 600, 40).await;
    let hold2_hash_hex = dunder::hex::encode(&hold2_hash);
    let (code, body) = post_withdraw(
        ctx.http,
        &s2_url,
        ctx.alice_lnd,
        ctx.alice_pubkey,
        &hold2_pr,
    )
    .await;
    assert_eq!(code, 200, "s2 withdraw body={body}");
    let hold2_id = must_some(body["withdrawal"]["id"].as_i64(), "hold2 id");

    // Wait until wallet holds the HTLC AND row is `sent`, then stop Dunder while held.
    wait_for_invoice_state(
        ctx.alice_lnd,
        &hold2_hash,
        InvoiceState::Accepted as i32,
        Duration::from_secs(10),
    )
    .await;
    wait_for_withdrawal_state(&app2, hold2_id, "sent", Duration::from_secs(5)).await;
    must(app2.shutdown().await, "shutdown s2 while withdrawal sent");

    // Restart Dunder; row starts as `sent`, then wallet settles -> resolved to `paid` via tracking.
    let app2_restarted = must(
        App::start_with_box_timings(s2_config, ctx.fast_timings).await,
        "restart s2 dunder",
    );
    let s2_restarted_url = format!("http://{}", app2_restarted.listen_addr());

    must(
        ctx.alice_lnd
            .invoices()
            .settle_invoice(SettleInvoiceMsg {
                preimage: hold2_preimage.to_vec(),
            })
            .await,
        "settle hold2 after restart",
    );

    wait_for_withdrawal_state(&app2_restarted, hold2_id, "paid", Duration::from_secs(10)).await;
    assert_eq!(
        query_box_status_balance(ctx.http, &s2_restarted_url, ctx.alice_lnd, ctx.alice_pubkey)
            .await,
        0
    );
    let paid_msat = wait_for_invoice_state(
        ctx.alice_lnd,
        &hold2_hash,
        InvoiceState::Settled as i32,
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(paid_msat, 20_000);

    // Confirm lnd recorded exactly one payment for hold2's payment hash.
    let all_payments = must(
        ctx.dunder_lnd
            .lightning()
            .list_payments(ListPaymentsRequest {
                include_incomplete: true,
                index_offset: 0,
                max_payments: 500,
                reversed: false,
                ..Default::default()
            })
            .await,
        "dunder ListPayments after s2",
    )
    .into_inner();
    let matching: Vec<_> = all_payments
        .payments
        .iter()
        .filter(|p| p.payment_hash == hold2_hash_hex)
        .collect();
    assert_eq!(matching.len(), 1, "expected exactly 1 payment for hold2");
    assert_eq!(matching[0].status, PaymentStatus::Succeeded as i32);
    assert_eq!(matching[0].value_msat, 20_000);

    must(app2_restarted.shutdown().await, "shutdown s2 restarted");
}

async fn run_withdraw_scenario_3(ctx: &mut WithdrawScenarioCtx<'_>, dir: &std::path::Path) {
    let (s3_config, _) = must(
        write_dunder_config_with_custodial_lightning_box(
            ctx.cluster,
            "dunder",
            dir,
            custodial_lb_config(true, true),
        )
        .await,
        "write s3 config",
    );
    let app3 = must(
        App::start_with_box_timings(s3_config.clone(), ctx.fast_timings).await,
        "start s3 dunder",
    );
    let s3_url = format!("http://{}", app3.listen_addr());

    register_box_user(ctx.http, &s3_url, ctx.alice_lnd, ctx.alice_pubkey, "alice1").await;
    credit_custodial_balance(
        ctx.http,
        &s3_url,
        ctx.payer_lnd,
        ctx.alice_lnd,
        ctx.alice_pubkey,
        "alice1",
        30_000,
    )
    .await;
    must(
        app3.shutdown().await,
        "shutdown s3 before injecting sent row",
    );

    // With Dunder stopped, write a `sent` row for a payment hash lnd has never seen.
    let unseen_hash =
        must(dunder::preimage::Preimage::generate(), "unseen hash").payment_hash_hex();
    let now_secs = dunder::time::unix_now_secs();
    let s3_db = must(
        dunder::db::Db::open(&s3_config.database_path).await,
        "open s3 db offline",
    );
    let unseen_id: i64 = must(
        s3_db
            .call(move |conn| {
                let user_id: i64 =
                    conn.query_row("SELECT id FROM box_user LIMIT 1", [], |r| r.get(0))?;
                conn.execute(
                    "INSERT INTO box_withdrawal (
                        user_id, payment_hash, payment_request, amount_msat, state,
                        expires_at, created_at, updated_at
                     ) VALUES (?1, ?2, 'lnbc200n1unseenbynode', 20000, 'reserved', ?3, ?4, ?4)",
                    (&user_id, &unseen_hash, &(now_secs + 600), &now_secs),
                )?;
                let id = conn.last_insert_rowid();
                conn.execute(
                    "UPDATE box_withdrawal SET state = 'sent', updated_at = ?1 WHERE id = ?2",
                    (&(now_secs + 1), &id),
                )?;
                Ok(id)
            })
            .await,
        "insert sent withdrawal for unseen hash",
    );
    s3_db.close().await;

    // First restart: resolver queries lnd (`NOT_FOUND`) -> row becomes `unknown`.
    let app3_run1 = must(
        App::start_with_box_timings(s3_config.clone(), ctx.fast_timings).await,
        "start s3 run1",
    );
    let s3_run1_url = format!("http://{}", app3_run1.listen_addr());

    let (_, first_unknown_since) =
        wait_for_withdrawal_state(&app3_run1, unseen_id, "unknown", Duration::from_secs(10)).await;
    assert!(
        first_unknown_since.is_some(),
        "unknown_since must be recorded when moving sent -> unknown"
    );

    let status_u1 = query_box_status(ctx.http, &s3_run1_url, ctx.alice_lnd, ctx.alice_pubkey).await;
    assert_eq!(status_u1["balanceMsat"], 10_000);
    assert_eq!(status_u1["latestWithdrawal"]["state"], "unknown");

    // A new withdrawal is refused while the unknown withdrawal exists.
    let (blocked_pr, _) = add_wallet_invoice(ctx.alice_lnd, 5_000, 600, 40).await;
    let (code, body) = post_withdraw(
        ctx.http,
        &s3_run1_url,
        ctx.alice_lnd,
        ctx.alice_pubkey,
        &blocked_pr,
    )
    .await;
    assert_eq!(code, 409, "withdraw while unknown body={body}");
    assert_eq!(body["code"], "WITHDRAWAL_IN_PROGRESS");

    must(app3_run1.shutdown().await, "shutdown s3 run1");

    // Starting with Lightning Box off must be refused while the unknown withdrawal exists.
    let mut s3_lb_off = s3_config.clone();
    s3_lb_off.lightning_box = None;
    match App::start(s3_lb_off).await {
        Err(AppError::LightningBoxDisabledWithCustodialState {
            total_balance_msat,
            unfinished_payments,
            unfinished_withdrawals,
        }) => {
            assert_eq!(total_balance_msat, 10_000);
            assert_eq!(unfinished_payments, 0);
            assert_eq!(unfinished_withdrawals, 1);
        }
        other => panic!("expected startup refusal for unknown withdrawal, got {other:?}"),
    }

    // Second restart: row stays `unknown` with the same `unknown_since` and deducted balance.
    let app3_run2 = must(
        App::start_with_box_timings(s3_config, ctx.fast_timings).await,
        "start s3 run2",
    );
    let s3_run2_url = format!("http://{}", app3_run2.listen_addr());
    tokio::time::sleep(Duration::from_millis(350)).await;

    let (state_after, unknown_since_after) =
        wait_for_withdrawal_state(&app3_run2, unseen_id, "unknown", Duration::from_secs(5)).await;
    assert_eq!(state_after, "unknown");
    assert_eq!(unknown_since_after, first_unknown_since);
    assert_eq!(
        query_box_status_balance(ctx.http, &s3_run2_url, ctx.alice_lnd, ctx.alice_pubkey).await,
        10_000
    );
    let (code, body) = post_withdraw(
        ctx.http,
        &s3_run2_url,
        ctx.alice_lnd,
        ctx.alice_pubkey,
        &blocked_pr,
    )
    .await;
    assert_eq!(
        code, 409,
        "withdraw still refused after second restart: {body}"
    );
    assert_eq!(body["code"], "WITHDRAWAL_IN_PROGRESS");

    must(app3_run2.shutdown().await, "shutdown s3 run2");
}

async fn run_withdraw_scenario_4(ctx: &mut WithdrawScenarioCtx<'_>, dir: &std::path::Path) {
    use lnd_grpc_rust::lnrpc::ListPaymentsRequest;
    use lnd_grpc_rust::lnrpc::payment::PaymentStatus;

    let (s4_config, _) = must(
        write_dunder_config_with_custodial_lightning_box(
            ctx.cluster,
            "dunder",
            dir,
            custodial_lb_config(true, true),
        )
        .await,
        "write s4 config",
    );
    let app4 = must(
        App::start_with_box_timings(s4_config, ctx.fast_timings).await,
        "start s4 dunder",
    );
    let s4_url = format!("http://{}", app4.listen_addr());

    register_box_user(ctx.http, &s4_url, ctx.alice_lnd, ctx.alice_pubkey, "alice1").await;
    let credited_msat: u64 = 25_000;
    credit_custodial_balance(
        ctx.http,
        &s4_url,
        ctx.payer_lnd,
        ctx.alice_lnd,
        ctx.alice_pubkey,
        "alice1",
        credited_msat,
    )
    .await;

    // Snapshot lnd's payment index before the concurrent withdrawals.
    let before_payments = must(
        ctx.dunder_lnd
            .lightning()
            .list_payments(ListPaymentsRequest {
                include_incomplete: true,
                index_offset: 0,
                max_payments: 500,
                reversed: false,
                ..Default::default()
            })
            .await,
        "dunder ListPayments before s4 race",
    )
    .into_inner();
    let before_index = before_payments.last_index_offset;

    // Prepare 5 distinct full-balance invoices and pre-signed requests, then fire all 5 at once.
    let mut signed_reqs = Vec::with_capacity(5);
    for _ in 0..5 {
        let (pr, _) = add_wallet_invoice(ctx.alice_lnd, credited_msat as i64, 600, 40).await;
        let req = must(
            sign_wallet_request(
                ctx.alice_lnd,
                ctx.alice_pubkey,
                "/api/v1/box/withdraw",
                json!({ "paymentRequest": pr }),
            )
            .await,
            "sign concurrent withdraw",
        );
        signed_reqs.push(req);
    }

    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(5));
    let mut race_set = tokio::task::JoinSet::new();
    for req in signed_reqs {
        let http = ctx.http.clone();
        let url = format!("{s4_url}/api/v1/box/withdraw");
        let barrier = std::sync::Arc::clone(&barrier);
        race_set.spawn(async move {
            barrier.wait().await;
            let resp = must(
                http.post(url).json(&req).send().await,
                "concurrent withdraw",
            );
            let status = resp.status().as_u16();
            let body: Value = must(resp.json().await, "parse concurrent withdraw JSON");
            (status, body)
        });
    }

    let mut accepted_ids = Vec::new();
    let mut refused_count = 0usize;
    while let Some(joined) = race_set.join_next().await {
        let (status, body) = must(joined, "join race task");
        if status == 200 {
            accepted_ids.push(must_some(body["withdrawal"]["id"].as_i64(), "winner id"));
        } else {
            assert!(
                status == 400 || status == 409,
                "unexpected refusal status {status}: {body}"
            );
            refused_count += 1;
        }
    }
    assert_eq!(
        accepted_ids.len(),
        1,
        "exactly one concurrent full-balance withdrawal must be accepted"
    );
    assert_eq!(refused_count, 4);

    wait_for_withdrawal_state(&app4, accepted_ids[0], "paid", Duration::from_secs(10)).await;
    assert_eq!(
        query_box_status_balance(ctx.http, &s4_url, ctx.alice_lnd, ctx.alice_pubkey).await,
        0
    );

    // Further withdrawal of 1 sat (1_000 msat) is refused.
    let (one_sat_pr, _) = add_wallet_invoice(ctx.alice_lnd, 1_000, 600, 40).await;
    let (code, body) = post_withdraw(
        ctx.http,
        &s4_url,
        ctx.alice_lnd,
        ctx.alice_pubkey,
        &one_sat_pr,
    )
    .await;
    assert_eq!(code, 400, "1 sat after full withdrawal body={body}");
    assert_eq!(body["code"], "EXCEEDS_BALANCE");

    // Verify lnd's payment log: sum paid to the wallet in Scenario 4 <= credited_msat.
    let after_payments = must(
        ctx.dunder_lnd
            .lightning()
            .list_payments(ListPaymentsRequest {
                include_incomplete: true,
                index_offset: before_index,
                max_payments: 500,
                reversed: false,
                ..Default::default()
            })
            .await,
        "dunder ListPayments after s4 race",
    )
    .into_inner();
    let mut total_paid_msat: i64 = 0;
    for p in &after_payments.payments {
        if p.status != PaymentStatus::Failed as i32 {
            total_paid_msat = must_some(total_paid_msat.checked_add(p.value_msat), "sum paid msat");
        }
    }
    assert_eq!(total_paid_msat, credited_msat as i64);

    must(app4.shutdown().await, "shutdown s4");
}

/// Runs all four Lightning Box LB4 custodial withdrawal scenarios on real lnd nodes with a
/// macaroon baked from both permission files (`AddInvoice`, `DecodePayReq`, `SendPaymentV2`,
/// `TrackPaymentV2`):
/// 1. Withdraw happy path (WebSocket balance push, status, exact amount) and refusals
///    (wrong destination, over balance, duplicate invoice, already paid by hand by Dunder,
///    concurrent withdrawal while first is held by hold invoice, `withdrawalsEnabled: false`).
/// 2. Restart between `sent` and result (wallet holds invoice, Dunder stops and restarts,
///    wallet settles, row becomes `paid` and wallet is paid once).
/// 3. lnd has no such payment (`sent` row for unseen hash -> `unknown`, stays `unknown` across
///    restarts, amount stays deducted, new withdrawal refused, startup with LB off refused).
/// 4. Never more out than in (5 concurrent full-balance withdrawals with distinct invoices:
///    exactly one accepted, further 1 sat refused, total paid by lnd <= credited sum).
#[tokio::test]
async fn lightning_box_custodial_withdrawing_restart_unknown_and_race() {
    use dunder::lightning_box::LightningBoxTimings;
    use lnd_grpc_rust::lnrpc::payment::PaymentStatus;

    let nodes = [
        dunder_lnd_node("dunder"),
        wallet_lnd_node("alice"),
        wallet_lnd_node("payer"),
    ];

    with_cluster(nodes, |cluster| async move {
        let temp_dir = must(TempDir::new("lightning-box-withdraw"), "create temp dir");

        must(
            cluster
                .fund_nodes_with_amount(["dunder", "payer"], 0.1)
                .await,
            "fund dunder and payer",
        );
        must(
            cluster
                .open_channel_with_amount("dunder", "alice", 200_000)
                .await,
            "open dunder -> alice channel",
        );
        must(
            cluster
                .open_channel_with_amount("payer", "dunder", 300_000)
                .await,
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

        // Warm up the dunder -> alice channel before any withdrawal so lnd is ready to send
        // over it without needing a retry (Dunder never retries a payout).
        let (warmup_pr, _) = add_wallet_invoice(&mut alice_lnd, 1_000, 600, 40).await;
        assert_eq!(
            send_payment_to_completion(&mut dunder_lnd, &warmup_pr).await,
            PaymentStatus::Succeeded as i32
        );

        let http = must(
            Client::builder().timeout(Duration::from_secs(20)).build(),
            "build reqwest client",
        );

        let fast_timings = LightningBoxTimings {
            custodial_poll_interval: Duration::from_millis(100),
            withdrawal_poll_interval: Duration::from_millis(100),
            ..LightningBoxTimings::default()
        };

        let mut ctx = WithdrawScenarioCtx {
            cluster: &cluster,
            http: &http,
            dunder_lnd: &mut dunder_lnd,
            alice_lnd: &mut alice_lnd,
            payer_lnd: &mut payer_lnd,
            alice_pubkey: &alice_pubkey,
            fast_timings,
        };

        Box::pin(run_withdraw_scenario_1(
            &mut ctx,
            &temp_dir.path().join("s1"),
        ))
        .await;
        Box::pin(run_withdraw_scenario_2(
            &mut ctx,
            &temp_dir.path().join("s2"),
        ))
        .await;
        Box::pin(run_withdraw_scenario_3(
            &mut ctx,
            &temp_dir.path().join("s3"),
        ))
        .await;
        Box::pin(run_withdraw_scenario_4(
            &mut ctx,
            &temp_dir.path().join("s4"),
        ))
        .await;

        cluster
    })
    .await;
}

struct SeededAdmin {
    pubkey: String,
    cookie: String,
    origin: String,
}

impl SeededAdmin {
    async fn seed(app: &AppHandle) -> Self {
        let pubkey = format!("02{}", "e".repeat(64));
        let session_token = must(dunder::random::random_hex::<32>(), "random session token");
        let token_hash = dunder::admin::auth::hash_session_token(&session_token);
        let pk = pubkey.clone();
        let th = token_hash.clone();
        let now = dunder::time::unix_now_secs();
        must(
            app.db()
                .call(move |conn| {
                    let _ = dunder::db::insert_admin(conn, &pk, "LB5 Admin", now)?;
                    let sess = dunder::db::create_admin_session(conn, &th, &pk, &|| now)?;
                    assert!(sess.is_some());
                    Ok(())
                })
                .await,
            "seed admin session",
        );
        Self {
            pubkey,
            cookie: format!("__Host-dunder_session={session_token}"),
            origin: format!("https://{TEST_DOMAIN}"),
        }
    }

    async fn get(&self, http: &Client, base_url: &str, path: &str) -> (u16, Value) {
        let resp = must(
            http.get(format!("{base_url}{path}"))
                .header("x-forwarded-proto", "https")
                .header("sec-fetch-site", "same-origin")
                .header("cookie", &self.cookie)
                .send()
                .await,
            &format!("admin GET {path}"),
        );
        let status = resp.status().as_u16();
        let body: Value = must(resp.json().await, &format!("parse admin GET {path}"));
        (status, body)
    }

    async fn post(
        &self,
        http: &Client,
        base_url: &str,
        path: &str,
        payload: Value,
    ) -> (u16, Value) {
        let resp = must(
            http.post(format!("{base_url}{path}"))
                .header("x-forwarded-proto", "https")
                .header("origin", &self.origin)
                .header("sec-fetch-site", "same-origin")
                .header("cookie", &self.cookie)
                .header("dunder-acting-admin", &self.pubkey)
                .json(&payload)
                .send()
                .await,
            &format!("admin POST {path}"),
        );
        let status = resp.status().as_u16();
        let body: Value = must(resp.json().await, &format!("parse admin POST {path}"));
        (status, body)
    }
}

struct AdminScenarioCtx<'a> {
    cluster: &'a dunder_e2e::TestCluster,
    http: &'a Client,
    dunder_lnd: &'a mut lnd_grpc_rust::LndClient,
    alice_lnd: &'a mut lnd_grpc_rust::LndClient,
    payer_lnd: &'a mut lnd_grpc_rust::LndClient,
    alice_pubkey: &'a str,
    payer_pubkey: &'a str,
    fast_timings: dunder::lightning_box::LightningBoxTimings,
}

async fn write_admin_lb_config(
    cluster: &dunder_e2e::TestCluster,
    dir: &std::path::Path,
) -> dunder::config::Config {
    let (mut cfg, _) = must(
        write_dunder_config_with_custodial_lightning_box(
            cluster,
            "dunder",
            dir,
            custodial_lb_config(true, true),
        )
        .await,
        "write admin lb config",
    );
    cfg.limits.trusted_proxies = vec!["127.0.0.1".to_string()];
    cfg
}

async fn seed_unknown_withdrawal_while_stopped(
    db_path: &str,
    user_id: i64,
    payment_hash: &str,
    payment_request: &str,
    amount_msat: i64,
    expires_at: i64,
) -> i64 {
    let db = must(dunder::db::Db::open(db_path).await, "open stopped db");
    let now = dunder::time::unix_now_secs();
    let hash = payment_hash.to_string();
    let pr = payment_request.to_string();
    let w_id: i64 = must(
        db.call(move |conn| {
            let created_at = now.saturating_sub(7_200);
            let sent_at = now.saturating_sub(7_100);
            let unknown_at = now.saturating_sub(7_000);
            conn.execute(
                "INSERT INTO box_withdrawal (
                    user_id, payment_hash, payment_request, amount_msat, state,
                    expires_at, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, 'reserved', ?5, ?6, ?6)",
                (user_id, hash, pr, amount_msat, expires_at, created_at),
            )?;
            let id = conn.last_insert_rowid();
            conn.execute(
                "UPDATE box_withdrawal SET state = 'sent', updated_at = ?1 WHERE id = ?2",
                (sent_at, id),
            )?;
            conn.execute(
                "UPDATE box_withdrawal
                 SET state = 'unknown', unknown_since = ?1, updated_at = ?1
                 WHERE id = ?2",
                (unknown_at, id),
            )?;
            Ok(id)
        })
        .await,
        "seed unknown withdrawal",
    );
    db.close().await;
    w_id
}

async fn run_admin_scenario_1_fail_withdrawal(
    ctx: &mut AdminScenarioCtx<'_>,
    dir: &std::path::Path,
) {
    use lnd_grpc_rust::invoicesrpc::CancelInvoiceMsg;
    use lnd_grpc_rust::lnrpc::invoice::InvoiceState;
    use lnd_grpc_rust::lnrpc::payment::PaymentStatus;

    let cfg = write_admin_lb_config(ctx.cluster, dir).await;
    let app = must(
        App::start_with_box_timings(cfg.clone(), ctx.fast_timings).await,
        "start admin s1 dunder",
    );
    let admin = SeededAdmin::seed(&app).await;
    let base_url = format!("http://{}", app.listen_addr());

    register_box_user(
        ctx.http,
        &base_url,
        ctx.alice_lnd,
        ctx.alice_pubkey,
        "alice1",
    )
    .await;
    credit_custodial_balance(
        ctx.http,
        &base_url,
        ctx.payer_lnd,
        ctx.alice_lnd,
        ctx.alice_pubkey,
        "alice1",
        40_000,
    )
    .await;

    // Verify overview, users search/detail, and daily stats.
    let (status, ov) = admin
        .get(ctx.http, &base_url, "/admin/api/box/overview")
        .await;
    assert_eq!(status, 200, "overview={ov}");
    assert_eq!(ov["enabled"], true);
    assert_eq!(ov["custodialEnabled"], true);
    assert_eq!(ov["withdrawalsEnabled"], true);
    assert_eq!(ov["paused"], false);
    assert_eq!(ov["withdrawalsPaused"], false);
    assert_eq!(ov["users"]["total"], 1);
    assert_eq!(ov["users"]["blocked"], 0);
    assert_eq!(ov["totalOwedMsat"], 40_000);

    let (status, users_body) = admin
        .get(ctx.http, &base_url, "/admin/api/box/users?q=alice")
        .await;
    assert_eq!(status, 200, "users={users_body}");
    let users_arr = must_some(users_body["users"].as_array(), "users array");
    assert_eq!(users_arr.len(), 1);
    let alice_id = must_some(users_arr[0]["id"].as_i64(), "alice id");
    assert_eq!(users_arr[0]["balanceMsat"], 40_000);

    let (status, detail_body) = admin
        .get(
            ctx.http,
            &base_url,
            &format!("/admin/api/box/users/{alice_id}"),
        )
        .await;
    assert_eq!(status, 200, "user detail={detail_body}");
    assert_eq!(detail_body["user"]["alias"], "alice1");
    assert_eq!(
        must_some(detail_body["payments"].as_array(), "detail payments").len(),
        1
    );

    let (status, stats_body) = admin
        .get(ctx.http, &base_url, "/admin/api/box/stats/daily?days=1")
        .await;
    assert_eq!(status, 200, "daily stats={stats_body}");
    let daily = must_some(stats_body["daily"].as_array(), "daily array");
    assert_eq!(daily.len(), 1);
    assert_eq!(daily[0]["usersRegistered"], 1);
    assert_eq!(daily[0]["paymentsCredited"]["count"], 1);
    assert_eq!(daily[0]["paymentsCredited"]["creditedMsat"], 40_000);

    // 1a. Refused while lnd has the payment (in-flight hold invoice paid by Dunder's lnd by hand).
    must(
        app.shutdown().await,
        "stop s1 before seeding inflight unknown",
    );
    let (_preimage, hold_hash, hold_pr) =
        add_wallet_hold_invoice(ctx.alice_lnd, 10_000, 600, 40).await;
    let hold_hash_hex = dunder::hex::encode(&hold_hash);

    let mut dunder_payer = ctx.dunder_lnd.clone();
    let hold_pr_for_pay = hold_pr.clone();
    let pay_handle = tokio::spawn(async move {
        send_payment_to_completion(&mut dunder_payer, &hold_pr_for_pay).await
    });
    wait_for_invoice_state(
        ctx.alice_lnd,
        &hold_hash,
        InvoiceState::Accepted as i32,
        Duration::from_secs(10),
    )
    .await;

    let now = dunder::time::unix_now_secs();
    let w_inflight_id = seed_unknown_withdrawal_while_stopped(
        &cfg.database_path,
        alice_id,
        &hold_hash_hex,
        &hold_pr,
        10_000,
        now - 3_600,
    )
    .await;

    let app = must(
        App::start_with_box_timings(cfg.clone(), ctx.fast_timings).await,
        "restart s1 with inflight unknown",
    );
    let base_url = format!("http://{}", app.listen_addr());

    // List withdrawals: paymentRequest must never appear.
    let (status, w_list) = admin
        .get(
            ctx.http,
            &base_url,
            "/admin/api/box/withdrawals?state=unknown",
        )
        .await;
    assert_eq!(status, 200, "withdrawals list={w_list}");
    let w_arr = must_some(w_list["withdrawals"].as_array(), "withdrawals array");
    assert_eq!(w_arr.len(), 1);
    assert_eq!(w_arr[0]["id"], w_inflight_id);
    assert!(w_arr[0].get("paymentRequest").is_none());

    let fail_path = format!("/admin/api/box/withdrawals/{w_inflight_id}/fail");

    // Refused without each of the two statements (400, nothing else looked at).
    let (status, body) = admin
        .post(
            ctx.http,
            &base_url,
            &fail_path,
            json!({ "lndRestarted": false, "paymentHistoryIntact": true, "note": "e2e" }),
        )
        .await;
    assert_eq!(status, 400, "missing lndRestarted body={body}");
    assert_eq!(body["code"], "INVALID_REQUEST");

    let (status, body) = admin
        .post(
            ctx.http,
            &base_url,
            &fail_path,
            json!({ "lndRestarted": true, "paymentHistoryIntact": false, "note": "e2e" }),
        )
        .await;
    assert_eq!(status, 400, "missing paymentHistoryIntact body={body}");
    assert_eq!(body["code"], "INVALID_REQUEST");

    // And without a note saying why.
    let (status, body) = admin
        .post(
            ctx.http,
            &base_url,
            &fail_path,
            json!({ "lndRestarted": true, "paymentHistoryIntact": true }),
        )
        .await;
    assert_eq!(status, 400, "missing note body={body}");
    assert_eq!(body["code"], "INVALID_REQUEST");

    // Refused while lnd has the in-flight payment (409 LND_HAS_PAYMENT).
    let (status, body) = admin
        .post(
            ctx.http,
            &base_url,
            &fail_path,
            json!({ "lndRestarted": true, "paymentHistoryIntact": true, "note": "e2e" }),
        )
        .await;
    assert_eq!(status, 409, "inflight lnd payment body={body}");
    assert_eq!(body["code"], "LND_HAS_PAYMENT");
    assert_eq!(
        query_box_status_balance(ctx.http, &base_url, ctx.alice_lnd, ctx.alice_pubkey).await,
        30_000
    );

    // Cancel the held invoice on Alice so lnd fails the payment and the worker clears w_inflight_id.
    must(
        ctx.alice_lnd
            .invoices()
            .cancel_invoice(CancelInvoiceMsg {
                payment_hash: hold_hash.to_vec(),
            })
            .await,
        "cancel held invoice on alice",
    );
    let pay_status = must(
        tokio::time::timeout(Duration::from_secs(15), pay_handle).await,
        "join cancelled hold payment",
    );
    assert_eq!(must(pay_status, "pay task"), PaymentStatus::Failed as i32);
    wait_for_withdrawal_state(&app, w_inflight_id, "failed", Duration::from_secs(10)).await;
    assert_eq!(
        query_box_status_balance(ctx.http, &base_url, ctx.alice_lnd, ctx.alice_pubkey).await,
        40_000
    );

    // 1b. Refused while the invoice has not been expired for 10 minutes.
    must(
        app.shutdown().await,
        "stop s1 before seeding recent unknown",
    );
    let fresh_hash = must(dunder::random::random_hex::<32>(), "fresh unseen hash");
    let now = dunder::time::unix_now_secs();
    let w_fresh_id = seed_unknown_withdrawal_while_stopped(
        &cfg.database_path,
        alice_id,
        &fresh_hash,
        "lnbc150n1unseenrecent",
        15_000,
        now - 100,
    )
    .await;

    let app = must(
        App::start_with_box_timings(cfg.clone(), ctx.fast_timings).await,
        "restart s1 with recent unknown",
    );
    let base_url = format!("http://{}", app.listen_addr());
    let (status, body) = admin
        .post(
            ctx.http,
            &base_url,
            &format!("/admin/api/box/withdrawals/{w_fresh_id}/fail"),
            json!({ "lndRestarted": true, "paymentHistoryIntact": true, "note": "e2e" }),
        )
        .await;
    assert_eq!(status, 409, "not expired 10m body={body}");
    assert_eq!(body["code"], "WITHDRAWAL_NOT_EXPIRED_LONG_ENOUGH");

    // 1c. Accepted for an `unknown` row whose hash lnd has never seen and expiry is long past.
    must(app.shutdown().await, "stop s1 before seeding old unknown");
    {
        let db = must(
            dunder::db::Db::open(&cfg.database_path).await,
            "open db to clear w_fresh",
        );
        let now = dunder::time::unix_now_secs();
        must(
            db.call(move |conn| {
                let changed = conn.execute(
                    "UPDATE box_withdrawal
                     SET state = 'failed', failure = 'lnd_failed',
                         lnd_failure_reason = 'FAILURE_REASON_TIMEOUT', updated_at = ?1
                     WHERE id = ?2",
                    (now, w_fresh_id),
                )?;
                assert_eq!(changed, 1);
                Ok(())
            })
            .await,
            "clear w_fresh_id",
        );
        db.close().await;
    }

    let old_hash = must(dunder::random::random_hex::<32>(), "old unseen hash");
    let now = dunder::time::unix_now_secs();
    let w_old_id = seed_unknown_withdrawal_while_stopped(
        &cfg.database_path,
        alice_id,
        &old_hash,
        "lnbc150n1unseenold",
        15_000,
        now - 3_600,
    )
    .await;

    let app = must(
        App::start_with_box_timings(cfg, ctx.fast_timings).await,
        "restart s1 with old unseen unknown",
    );
    let addr = app.listen_addr();
    let base_url = format!("http://{addr}");
    let old_fail_path = format!("/admin/api/box/withdrawals/{w_old_id}/fail");

    // Connect Alice WS to verify balance push when admin fails the withdrawal.
    let (mut alice_ws, ready) = connect_and_auth_ws(addr, ctx.alice_lnd, ctx.alice_pubkey).await;
    assert_eq!(ready["balanceMsat"], 25_000);

    // Unauthenticated call changes nothing.
    let unauth_resp = must(
        ctx.http
            .post(format!("{base_url}{old_fail_path}"))
            .header("x-forwarded-proto", "https")
            .header("origin", &admin.origin)
            .json(&json!({ "lndRestarted": true, "paymentHistoryIntact": true, "note": "e2e" }))
            .send()
            .await,
        "unauthenticated fail-withdrawal",
    );
    assert_eq!(unauth_resp.status(), 401);

    // Call without Dunder-Acting-Admin header changes nothing.
    let no_header_resp = must(
        ctx.http
            .post(format!("{base_url}{old_fail_path}"))
            .header("x-forwarded-proto", "https")
            .header("origin", &admin.origin)
            .header("cookie", &admin.cookie)
            .json(&json!({ "lndRestarted": true, "paymentHistoryIntact": true, "note": "e2e" }))
            .send()
            .await,
        "missing acting-admin fail-withdrawal",
    );
    assert_eq!(no_header_resp.status(), 400);
    let no_header_body: Value = must(no_header_resp.json().await, "parse missing acting-admin");
    assert_eq!(no_header_body["code"], "ACTING_ADMIN_REQUIRED");
    assert_eq!(
        query_box_status_balance(ctx.http, &base_url, ctx.alice_lnd, ctx.alice_pubkey).await,
        25_000
    );

    // Authenticated call with both statements succeeds and returns amount to balance.
    let (status, body) = admin
        .post(
            ctx.http,
            &base_url,
            &old_fail_path,
            json!({
                "lndRestarted": true,
                "paymentHistoryIntact": true,
                "note": "verified lnd restart and history"
            }),
        )
        .await;
    assert_eq!(status, 200, "accepted fail-withdrawal body={body}");
    assert_eq!(body["withdrawal"]["state"], "failed");
    assert_eq!(body["withdrawal"]["failure"], "admin");
    assert!(body["withdrawal"].get("paymentRequest").is_none());
    assert_eq!(body["balanceMsat"], 40_000);
    assert_eq!(body["action"]["action"], "fail_withdrawal");
    assert_eq!(body["action"]["lndRestarted"], true);
    assert_eq!(body["action"]["paymentHistoryIntact"], true);
    assert_eq!(body["action"]["note"], "verified lnd restart and history");

    // Live balance push arrived on Alice's WebSocket.
    let bal_msg = must(
        alice_ws.recv_json(Duration::from_secs(5)).await,
        "alice ws balance push after admin fail",
    );
    assert_eq!(bal_msg["type"], "balance");
    assert_eq!(bal_msg["balanceMsat"], 40_000);
    drop(alice_ws);

    assert_eq!(
        query_box_status_balance(ctx.http, &base_url, ctx.alice_lnd, ctx.alice_pubkey).await,
        40_000
    );

    // One fail_withdrawal action row exists with both statements.
    let (status, actions_body) = admin
        .get(ctx.http, &base_url, "/admin/api/box/actions")
        .await;
    assert_eq!(status, 200, "actions={actions_body}");
    let actions = must_some(actions_body["actions"].as_array(), "actions array");
    assert_eq!(actions.len(), 1);
    assert_eq!(actions[0]["action"], "fail_withdrawal");
    assert_eq!(actions[0]["withdrawalId"], w_old_id);
    assert_eq!(actions[0]["lndRestarted"], true);
    assert_eq!(actions[0]["paymentHistoryIntact"], true);

    // Second call is refused.
    let (status, body) = admin
        .post(
            ctx.http,
            &base_url,
            &old_fail_path,
            json!({ "lndRestarted": true, "paymentHistoryIntact": true, "note": "e2e" }),
        )
        .await;
    assert_eq!(status, 409, "second fail-withdrawal body={body}");
    assert_eq!(body["code"], "WITHDRAWAL_NOT_UNKNOWN");

    must(app.shutdown().await, "shutdown admin s1");
}

async fn run_admin_scenario_2_pause(ctx: &mut AdminScenarioCtx<'_>, dir: &std::path::Path) {
    use dunder_e2e::ws_client::TestWsClient;

    let cfg = write_admin_lb_config(ctx.cluster, dir).await;
    let app = must(
        App::start_with_box_timings(cfg.clone(), ctx.fast_timings).await,
        "start admin s2 dunder",
    );
    let admin = SeededAdmin::seed(&app).await;
    let addr = app.listen_addr();
    let base_url = format!("http://{addr}");

    register_box_user(
        ctx.http,
        &base_url,
        ctx.alice_lnd,
        ctx.alice_pubkey,
        "alice1",
    )
    .await;
    credit_custodial_balance(
        ctx.http,
        &base_url,
        ctx.payer_lnd,
        ctx.alice_lnd,
        ctx.alice_pubkey,
        "alice1",
        20_000,
    )
    .await;

    let (mut alice_ws, _ready) = connect_and_auth_ws(addr, ctx.alice_lnd, ctx.alice_pubkey).await;

    // Pause Lightning Box.
    let (status, body) = admin
        .post(
            ctx.http,
            &base_url,
            "/admin/api/box/paused",
            json!({ "paused": true, "note": "planned pause" }),
        )
        .await;
    assert_eq!(status, 200, "pause body={body}");
    assert_eq!(body["paused"], true);
    assert_eq!(body["changed"], true);
    assert_eq!(body["action"]["action"], "pause");

    // Connected wallet is disconnected immediately.
    let close_code = must(
        alice_ws.expect_closed(Duration::from_secs(5)).await,
        "connected wallet must be disconnected on pause",
    );
    assert_eq!(close_code, Some(1001));

    // Wallet cannot connect again while paused (503 BOX_PAUSED before upgrade).
    let err = TestWsClient::connect(addr, "/api/v1/box/connect").await;
    assert!(err.is_err(), "ws connect must be refused while paused");

    // Registration is refused while paused.
    let reg_req = must(
        sign_wallet_request(
            ctx.payer_lnd,
            ctx.payer_pubkey,
            "/api/v1/box/register",
            json!({ "alias": "payer1" }),
        )
        .await,
        "sign payer register while paused",
    );
    let resp = must(
        ctx.http
            .post(format!("{base_url}/api/v1/box/register"))
            .json(&reg_req)
            .send()
            .await,
        "POST register while paused",
    );
    assert_eq!(resp.status(), 503);
    let reg_body: Value = must(resp.json().await, "parse paused register");
    assert_eq!(reg_body["code"], "BOX_PAUSED");

    // LNURL-pay answers an error while paused.
    let lnurl_resp = must(
        ctx.http
            .get(format!("{base_url}/.well-known/lnurlp/alice1"))
            .send()
            .await,
        "GET lnurlp while paused",
    );
    assert_eq!(lnurl_resp.status(), 200);
    let lnurl_body: Value = must(lnurl_resp.json().await, "parse paused lnurlp");
    assert_eq!(lnurl_body["status"], "ERROR");

    // Pause survives a restart.
    must(app.shutdown().await, "stop s2 while box paused");
    let app = must(
        App::start_with_box_timings(cfg.clone(), ctx.fast_timings).await,
        "restart s2 while box paused",
    );
    let addr = app.listen_addr();
    let base_url = format!("http://{addr}");

    let (status, ov) = admin
        .get(ctx.http, &base_url, "/admin/api/box/overview")
        .await;
    assert_eq!(status, 200);
    assert_eq!(ov["paused"], true);
    assert!(
        TestWsClient::connect(addr, "/api/v1/box/connect")
            .await
            .is_err()
    );

    // Resume Lightning Box -> registration, WS connect, and LNURL-pay work again.
    let (status, body) = admin
        .post(
            ctx.http,
            &base_url,
            "/admin/api/box/paused",
            json!({ "paused": false }),
        )
        .await;
    assert_eq!(status, 200, "resume body={body}");
    assert_eq!(body["paused"], false);
    assert_eq!(body["changed"], true);
    assert_eq!(body["action"]["action"], "resume");

    register_box_user(
        ctx.http,
        &base_url,
        ctx.payer_lnd,
        ctx.payer_pubkey,
        "payer1",
    )
    .await;
    let (mut alice_ws, _ready) = connect_and_auth_ws(addr, ctx.alice_lnd, ctx.alice_pubkey).await;

    // LNURL-pay forwards to Alice's connected wallet again.
    let http_clone = ctx.http.clone();
    let lnurl_url = format!("{base_url}/.well-known/lnurlp/alice1");
    let terms_task = tokio::spawn(async move {
        let resp = must(
            http_clone.get(lnurl_url).send().await,
            "GET lnurlp after resume",
        );
        must(resp.json::<Value>().await, "parse lnurlp after resume")
    });
    let pay_req = must(
        alice_ws.recv_json(Duration::from_secs(5)).await,
        "alice ws recv payRequest",
    );
    assert_eq!(pay_req["type"], "payRequest");
    let qid = must_some(pay_req["id"].as_u64(), "payRequest id");
    must(
        alice_ws
            .send_text(
                &json!({
                    "type": "payResponse",
                    "id": qid,
                    "minSendableMsat": 1_000,
                    "maxSendableMsat": 50_000,
                    "metadata": "[[\"text/plain\",\"hi\"]]"
                })
                .to_string(),
            )
            .await,
        "send payResponse",
    );
    let terms = must(
        tokio::time::timeout(Duration::from_secs(10), terms_task).await,
        "join lnurlp after resume",
    );
    let terms = must(terms, "lnurlp task");
    assert_eq!(terms["tag"], "payRequest");
    drop(alice_ws);

    // Pause withdrawals -> withdrawal request is refused, and survives a restart.
    let (status, body) = admin
        .post(
            ctx.http,
            &base_url,
            "/admin/api/box/withdrawals-paused",
            json!({ "paused": true, "note": "pause payouts" }),
        )
        .await;
    assert_eq!(status, 200, "pause withdrawals body={body}");
    assert_eq!(body["withdrawalsPaused"], true);
    assert_eq!(body["changed"], true);
    assert_eq!(body["action"]["action"], "pause_withdrawals");

    let (w_pr, _) = add_wallet_invoice(ctx.alice_lnd, 5_000, 600, 40).await;
    let (code, body) =
        post_withdraw(ctx.http, &base_url, ctx.alice_lnd, ctx.alice_pubkey, &w_pr).await;
    assert_eq!(code, 503, "withdraw while paused body={body}");
    assert_eq!(body["code"], "WITHDRAWALS_PAUSED");

    must(app.shutdown().await, "stop s2 while withdrawals paused");
    let app = must(
        App::start_with_box_timings(cfg, ctx.fast_timings).await,
        "restart s2 while withdrawals paused",
    );
    let base_url = format!("http://{}", app.listen_addr());

    let (status, ov) = admin
        .get(ctx.http, &base_url, "/admin/api/box/overview")
        .await;
    assert_eq!(status, 200);
    assert_eq!(ov["withdrawalsPaused"], true);

    let (code, body) =
        post_withdraw(ctx.http, &base_url, ctx.alice_lnd, ctx.alice_pubkey, &w_pr).await;
    assert_eq!(code, 503, "withdraw after restart still paused body={body}");
    assert_eq!(body["code"], "WITHDRAWALS_PAUSED");

    // Resume withdrawals -> accepted and paid.
    let (status, body) = admin
        .post(
            ctx.http,
            &base_url,
            "/admin/api/box/withdrawals-paused",
            json!({ "paused": false }),
        )
        .await;
    assert_eq!(status, 200, "resume withdrawals body={body}");
    assert_eq!(body["withdrawalsPaused"], false);
    assert_eq!(body["changed"], true);
    assert_eq!(body["action"]["action"], "resume_withdrawals");

    let (code, body) =
        post_withdraw(ctx.http, &base_url, ctx.alice_lnd, ctx.alice_pubkey, &w_pr).await;
    assert_eq!(code, 200, "withdraw after resume body={body}");
    let w_id = must_some(body["withdrawal"]["id"].as_i64(), "w_id after resume");
    wait_for_withdrawal_state(&app, w_id, "paid", Duration::from_secs(10)).await;
    assert_eq!(
        query_box_status_balance(ctx.http, &base_url, ctx.alice_lnd, ctx.alice_pubkey).await,
        15_000
    );

    must(app.shutdown().await, "shutdown admin s2");
}

async fn run_admin_scenario_3_block(ctx: &mut AdminScenarioCtx<'_>, dir: &std::path::Path) {
    use dunder_e2e::ws_client::TestWsClient;

    let cfg = write_admin_lb_config(ctx.cluster, dir).await;
    let app = must(
        App::start_with_box_timings(cfg, ctx.fast_timings).await,
        "start admin s3 dunder",
    );
    let admin = SeededAdmin::seed(&app).await;
    let addr = app.listen_addr();
    let base_url = format!("http://{addr}");

    register_box_user(
        ctx.http,
        &base_url,
        ctx.alice_lnd,
        ctx.alice_pubkey,
        "alice1",
    )
    .await;
    credit_custodial_balance(
        ctx.http,
        &base_url,
        ctx.payer_lnd,
        ctx.alice_lnd,
        ctx.alice_pubkey,
        "alice1",
        15_000,
    )
    .await;

    let (alice_id, alice_pay_id): (i64, String) = must(
        app.db()
            .call({
                let pk = ctx.alice_pubkey.to_string();
                move |conn| {
                    let row: (i64, String) = conn.query_row(
                        "SELECT id, pay_id FROM box_user WHERE pubkey = ?1",
                        [&pk],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )?;
                    Ok(row)
                }
            })
            .await,
        "load alice id and pay_id",
    );

    // Connect Alice over WebSocket, then block her.
    let (mut alice_ws, _ready) = connect_and_auth_ws(addr, ctx.alice_lnd, ctx.alice_pubkey).await;

    let (status, body) = admin
        .post(
            ctx.http,
            &base_url,
            &format!("/admin/api/box/users/{alice_id}/block"),
            json!({ "note": "blocked for test" }),
        )
        .await;
    assert_eq!(status, 200, "block body={body}");
    assert_eq!(body["user"]["blocked"], true);
    assert_eq!(body["user"]["connected"], false);
    assert_eq!(body["changed"], true);
    assert_eq!(body["action"]["action"], "block_user");

    // Existing WebSocket connection is closed.
    let close_code = must(
        alice_ws.expect_closed(Duration::from_secs(5)).await,
        "blocked user's ws must close",
    );
    assert_eq!(close_code, Some(1008));

    // Blocked user cannot authenticate a new WebSocket connection.
    let mut blocked_ws = must(
        TestWsClient::connect(addr, "/api/v1/box/connect").await,
        "connect ws as blocked alice",
    );
    let ch = must(
        blocked_ws.recv_json(Duration::from_secs(5)).await,
        "recv challenge for blocked alice",
    );
    let challenge = must_some(ch["challenge"].as_str(), "challenge str");
    let auth_body = must(
        sign_wallet_request(
            ctx.alice_lnd,
            ctx.alice_pubkey,
            "/api/v1/box/connect",
            json!({ "challenge": challenge }),
        )
        .await,
        "sign auth as blocked alice",
    );
    must(
        blocked_ws.send_text(&auth_body.to_string()).await,
        "send auth as blocked alice",
    );
    let blocked_code = must(
        blocked_ws.expect_closed(Duration::from_secs(5)).await,
        "blocked user must be closed after auth",
    );
    assert_eq!(blocked_code, Some(1008));

    // Payers get an LNURL error on terms and on both callback modes (wallet & custodial).
    for path in [
        "/.well-known/lnurlp/alice1".to_string(),
        format!("/api/v1/box/pay/{alice_pay_id}/wallet?amount=5000"),
        format!("/api/v1/box/pay/{alice_pay_id}/custodial?amount=5000"),
    ] {
        let resp = must(
            ctx.http.get(format!("{base_url}{path}")).send().await,
            &format!("GET {path} for blocked user"),
        );
        assert_eq!(resp.status(), 200);
        let err_body: Value = must(resp.json().await, &format!("parse {path}"));
        assert_eq!(
            err_body["status"], "ERROR",
            "expected LNURL ERROR for blocked user on {path}, got {err_body}"
        );
    }

    // Blocked user can still check status and withdraw their balance.
    let status_body = query_box_status(ctx.http, &base_url, ctx.alice_lnd, ctx.alice_pubkey).await;
    assert_eq!(status_body["user"]["blocked"], true);
    assert_eq!(status_body["balanceMsat"], 15_000);

    let (w_pr, _) = add_wallet_invoice(ctx.alice_lnd, 10_000, 600, 40).await;
    let (code, w_body) =
        post_withdraw(ctx.http, &base_url, ctx.alice_lnd, ctx.alice_pubkey, &w_pr).await;
    assert_eq!(code, 200, "blocked user withdraw body={w_body}");
    let w_id = must_some(w_body["withdrawal"]["id"].as_i64(), "blocked withdraw id");
    wait_for_withdrawal_state(&app, w_id, "paid", Duration::from_secs(10)).await;
    assert_eq!(
        query_box_status_balance(ctx.http, &base_url, ctx.alice_lnd, ctx.alice_pubkey).await,
        5_000
    );

    // Removing a user with records is refused; removing a clean user frees their alias.
    let (status, rm_body) = admin
        .post(
            ctx.http,
            &base_url,
            &format!("/admin/api/box/users/{alice_id}/remove"),
            json!({}),
        )
        .await;
    assert_eq!(status, 409, "remove user with records={rm_body}");
    assert_eq!(rm_body["code"], "USER_HAS_RECORDS");

    register_box_user(
        ctx.http,
        &base_url,
        ctx.payer_lnd,
        ctx.payer_pubkey,
        "payer1",
    )
    .await;
    let (status, payer_list) = admin
        .get(ctx.http, &base_url, "/admin/api/box/users?q=payer1")
        .await;
    assert_eq!(status, 200);
    let payer_id = must_some(payer_list["users"][0]["id"].as_i64(), "payer id");
    let (status, rm_payer) = admin
        .post(
            ctx.http,
            &base_url,
            &format!("/admin/api/box/users/{payer_id}/remove"),
            json!({ "note": "clean remove" }),
        )
        .await;
    assert_eq!(status, 200, "remove clean user={rm_payer}");
    assert_eq!(rm_payer["action"]["action"], "remove_user");
    assert_eq!(rm_payer["action"]["userAlias"], "payer1");
    assert_eq!(rm_payer["action"]["userPubkey"], ctx.payer_pubkey);
    // Alias is free again.
    register_box_user(
        ctx.http,
        &base_url,
        ctx.payer_lnd,
        ctx.payer_pubkey,
        "payer1",
    )
    .await;

    must(app.shutdown().await, "shutdown admin s3");

    // Disabled config check: overview answers `{"status":"OK","enabled":false}` and other box
    // admin routes answer `404 NOT_FOUND`.
    let off_dir = dir.join("disabled");
    let (mut off_cfg, _) = must(
        write_dunder_config_with_lightning_box(ctx.cluster, "dunder", &off_dir, None).await,
        "write disabled lb config",
    );
    off_cfg.limits.trusted_proxies = vec!["127.0.0.1".to_string()];
    let off_app = must(App::start(off_cfg).await, "start disabled lb dunder");
    let off_admin = SeededAdmin::seed(&off_app).await;
    let off_url = format!("http://{}", off_app.listen_addr());

    let (status, ov) = off_admin
        .get(ctx.http, &off_url, "/admin/api/box/overview")
        .await;
    assert_eq!(status, 200, "disabled overview={ov}");
    assert_eq!(ov, json!({ "status": "OK", "enabled": false }));

    let (status, body) = off_admin
        .get(ctx.http, &off_url, "/admin/api/box/users")
        .await;
    assert_eq!(status, 404, "disabled users={body}");
    assert_eq!(body["code"], "NOT_FOUND");

    let (status, body) = off_admin
        .post(
            ctx.http,
            &off_url,
            "/admin/api/box/paused",
            json!({ "paused": true }),
        )
        .await;
    assert_eq!(status, 404, "disabled paused={body}");
    assert_eq!(body["code"], "NOT_FOUND");

    must(off_app.shutdown().await, "shutdown disabled lb dunder");
}

/// Runs the Lightning Box LB5 admin API end-to-end scenarios on real lnd nodes:
/// 1. `fail-withdrawal`: refused without each statement, refused before 10m post-expiry,
///    refused while lnd has an in-flight payment (hold invoice), accepted for an unseen hash
///    past expiry + 10m (returns amount to balance, pushes WS balance, records one action row,
///    second call refused), and unauthenticated / missing acting-admin calls change nothing.
/// 2. Pause: Lightning Box pause disconnects wallets and refuses connect/register/LNURL-pay,
///    survives restart, resumes cleanly; withdrawals pause refuses withdrawals, survives restart,
///    resumes cleanly and pays.
/// 3. Block: blocked user is disconnected and cannot reconnect, payers get LNURL errors in
///    both modes, user can still check status and withdraw balance; clean removal frees alias;
///    disabled config answers `enabled: false` on overview and `404` elsewhere.
#[tokio::test]
async fn lightning_box_admin_api_fail_pause_and_block() {
    use dunder::lightning_box::LightningBoxTimings;
    use lnd_grpc_rust::lnrpc::payment::PaymentStatus;

    let nodes = [
        dunder_lnd_node("dunder"),
        wallet_lnd_node("alice"),
        wallet_lnd_node("payer"),
    ];

    with_cluster(nodes, |cluster| async move {
        let temp_dir = must(TempDir::new("lightning-box-admin"), "create temp dir");

        must(
            cluster
                .fund_nodes_with_amount(["dunder", "payer"], 0.1)
                .await,
            "fund dunder and payer",
        );
        must(
            cluster
                .open_channel_with_amount("dunder", "alice", 200_000)
                .await,
            "open dunder -> alice channel",
        );
        must(
            cluster
                .open_channel_with_amount("payer", "dunder", 300_000)
                .await,
            "open payer -> dunder channel",
        );

        let alice_pubkey = must_some(cluster.node("alice"), "alice node")
            .lnd()
            .public_key
            .clone();
        let payer_pubkey = must_some(cluster.node("payer"), "payer node")
            .lnd()
            .public_key
            .clone();

        let clients = must(cluster.connect_nodes().await, "connect lnd clients");
        let mut dunder_lnd = must_some(clients.get_cloned("dunder"), "dunder client");
        let mut alice_lnd = must_some(clients.get_cloned("alice"), "alice client");
        let mut payer_lnd = must_some(clients.get_cloned("payer"), "payer client");

        // Warm up the dunder -> alice channel before withdrawals.
        let (warmup_pr, _) = add_wallet_invoice(&mut alice_lnd, 1_000, 600, 40).await;
        assert_eq!(
            send_payment_to_completion(&mut dunder_lnd, &warmup_pr).await,
            PaymentStatus::Succeeded as i32
        );

        let http = must(
            Client::builder().timeout(Duration::from_secs(20)).build(),
            "build reqwest client",
        );

        let fast_timings = LightningBoxTimings {
            custodial_poll_interval: Duration::from_millis(100),
            withdrawal_poll_interval: Duration::from_millis(100),
            ..LightningBoxTimings::default()
        };

        let mut ctx = AdminScenarioCtx {
            cluster: &cluster,
            http: &http,
            dunder_lnd: &mut dunder_lnd,
            alice_lnd: &mut alice_lnd,
            payer_lnd: &mut payer_lnd,
            alice_pubkey: &alice_pubkey,
            payer_pubkey: &payer_pubkey,
            fast_timings,
        };

        Box::pin(run_admin_scenario_1_fail_withdrawal(
            &mut ctx,
            &temp_dir.path().join("s1"),
        ))
        .await;
        Box::pin(run_admin_scenario_2_pause(
            &mut ctx,
            &temp_dir.path().join("s2"),
        ))
        .await;
        Box::pin(run_admin_scenario_3_block(
            &mut ctx,
            &temp_dir.path().join("s3"),
        ))
        .await;

        cluster
    })
    .await;
}

/// Runs the LB7 read-only custodial audit end-to-end scenario on real lnd nodes:
/// 1. Credits a custodial payment for Alice, takes a clean pre-withdrawal copy of `dunder.db`,
///    then processes a custodial withdrawal for Alice.
/// 2. Runs the audit against the live database using a macaroon baked strictly from
///    `deploy/lnd-macaroon-permissions-audit.txt` and asserts matching numbers and exit code 0
///    (and confirms the audit macaroon cannot call write RPCs like `AddInvoice`).
/// 3. Stops Dunder, runs the audit against the untouched pre-withdrawal copy, and asserts it
///    reports the post-backup payout as a payment with no withdrawal row, the balance
///    difference, and exit code 2, while leaving the copy byte-for-byte unchanged.
#[tokio::test]
async fn lightning_box_custodial_audit_matches_live_and_catches_pre_withdrawal_backup() {
    use dunder::box_audit::{AuditMismatchKind, EXIT_CODE_NEEDS_PERSON, EXIT_CODE_OK, run_audit};
    use dunder::lightning_box::LightningBoxTimings;
    use lnd_grpc_rust::lnrpc::Invoice;

    let nodes = [
        dunder_lnd_node("dunder"),
        wallet_lnd_node("alice"),
        wallet_lnd_node("payer"),
    ];

    with_cluster(nodes, |cluster| async move {
        let temp_dir = must(TempDir::new("lightning-box-audit"), "create temp dir");

        must(
            cluster
                .fund_nodes_with_amount(["dunder", "payer"], 0.1)
                .await,
            "fund dunder and payer",
        );
        must(
            cluster
                .open_channel_with_amount("dunder", "alice", 200_000)
                .await,
            "open dunder -> alice channel",
        );
        must(
            cluster
                .open_channel_with_amount("payer", "dunder", 300_000)
                .await,
            "open payer -> dunder channel",
        );

        let dunder_pubkey = must_some(cluster.node("dunder"), "dunder node")
            .lnd()
            .public_key
            .clone();
        let alice_pubkey = must_some(cluster.node("alice"), "alice node")
            .lnd()
            .public_key
            .clone();

        let clients = must(cluster.connect_nodes().await, "connect lnd clients");
        let mut alice_lnd = must_some(clients.get_cloned("alice"), "alice client");
        let mut payer_lnd = must_some(clients.get_cloned("payer"), "payer client");

        // Bake the read-only audit macaroon strictly from deploy/lnd-macaroon-permissions-audit.txt.
        let audit_macaroon_hex = must(
            cluster.bake_dunder_audit_macaroon_hex("dunder").await,
            "bake audit macaroon",
        );
        let audit_macaroon_path = temp_dir.path().join("audit.macaroon");
        must(
            std::fs::write(
                &audit_macaroon_path,
                must(dunder::hex::decode(&audit_macaroon_hex), "decode audit mac"),
            ),
            "write audit.macaroon",
        );

        // Confirm the audit macaroon is read-only (refused for AddInvoice).
        let dunder_node = must_some(cluster.node("dunder"), "dunder node").lnd();
        let mut audit_client = must(
            lnd_grpc_rust::connect(
                dunder_node.cert_hex.clone(),
                audit_macaroon_hex,
                dunder_node.rpc_socket.clone(),
            )
            .await,
            "connect lnd with audit macaroon",
        );
        let add_inv_err = match audit_client
            .lightning()
            .add_invoice(Invoice {
                value_msat: 1_000,
                ..Default::default()
            })
            .await
        {
            Ok(_) => panic!("AddInvoice must be refused with the read-only audit macaroon"),
            Err(err) => err,
        };
        assert!(
            add_inv_err
                .message()
                .to_ascii_lowercase()
                .contains("permission denied"),
            "expected permission denied for AddInvoice on audit macaroon, got: {add_inv_err}"
        );

        let http = must(
            Client::builder().timeout(Duration::from_secs(20)).build(),
            "build reqwest client",
        );
        let fast_timings = LightningBoxTimings {
            custodial_poll_interval: Duration::from_millis(100),
            withdrawal_poll_interval: Duration::from_millis(100),
            ..LightningBoxTimings::default()
        };

        let (config, _) = must(
            write_dunder_config_with_custodial_lightning_box(
                &cluster,
                "dunder",
                temp_dir.path(),
                custodial_lb_config(true, true),
            )
            .await,
            "write audit scenario config",
        );

        // 1. Register Alice and credit 30,000 msat.
        let app = must(
            App::start_with_box_timings(config.clone(), fast_timings).await,
            "start dunder before backup",
        );
        let base_url = format!("http://{}", app.listen_addr());
        register_box_user(&http, &base_url, &mut alice_lnd, &alice_pubkey, "alice1").await;
        credit_custodial_balance(
            &http,
            &base_url,
            &mut payer_lnd,
            &mut alice_lnd,
            &alice_pubkey,
            "alice1",
            30_000,
        )
        .await;

        // 2. Stop Dunder cleanly to take a consistent copy of the database BEFORE the withdrawal.
        must(app.shutdown().await, "shutdown dunder before backup copy");
        let pre_withdraw_copy = temp_dir.path().join("pre-withdraw.db");
        must(
            std::fs::copy(&config.database_path, &pre_withdraw_copy),
            "copy pre-withdrawal database",
        );

        // 3. Restart Dunder and have Alice withdraw 20,000 msat (leaving 10,000 msat).
        let app = must(
            App::start_with_box_timings(config.clone(), fast_timings).await,
            "restart dunder for withdrawal",
        );
        let base_url = format!("http://{}", app.listen_addr());
        let (withdraw_pr, withdraw_hash) =
            add_wallet_invoice(&mut alice_lnd, 20_000, 600, 40).await;
        let withdraw_hash_hex = dunder::hex::encode(&withdraw_hash);
        let (status, body) = post_withdraw(
            &http,
            &base_url,
            &mut alice_lnd,
            &alice_pubkey,
            &withdraw_pr,
        )
        .await;
        assert_eq!(status, 200, "withdraw accepted: {body}");
        let withdrawal_id = must_some(body["withdrawal"]["id"].as_i64(), "withdrawal id");
        wait_for_withdrawal_state(&app, withdrawal_id, "paid", Duration::from_secs(15)).await;
        assert_eq!(
            query_box_status_balance(&http, &base_url, &mut alice_lnd, &alice_pubkey).await,
            10_000
        );

        // 4. Clean audit while Dunder is running, using the baked read-only audit macaroon.
        let live_report = must(
            run_audit(&config, None, Some(&audit_macaroon_path)).await,
            "run live audit with audit macaroon",
        );
        assert_eq!(live_report.lnd_pubkey, dunder_pubkey);
        assert_eq!(live_report.exit_code(), EXIT_CODE_OK);
        assert!(!live_report.needs_person());
        assert!(
            live_report.mismatches.is_empty(),
            "unexpected mismatches on live db: {:?}",
            live_report.mismatches
        );
        assert_eq!(live_report.wallets.len(), 1);
        let live_alice = &live_report.wallets[0];
        assert_eq!(live_alice.pubkey, alice_pubkey);
        assert_eq!(live_alice.alias.as_deref(), Some("alice1"));
        assert_eq!(live_alice.received_final_msat, 30_000);
        assert_eq!(live_alice.received_not_final_msat, 0);
        assert_eq!(live_alice.received_needs_review_msat, 0);
        assert_eq!(live_alice.paid_out_msat, 20_000);
        assert_eq!(live_alice.in_flight_msat, 0);
        assert_eq!(live_alice.owed_by_lnd_msat, 10_000);
        assert_eq!(live_alice.db_balance_msat, 10_000);
        assert_eq!(live_alice.difference_msat, 0);
        let live_text = live_report.format_plain_text();
        assert!(
            live_text.contains("Result: OK"),
            "live report:\n{live_text}"
        );

        // 5. Stop Dunder and audit the untouched pre-withdrawal copy.
        must(app.shutdown().await, "shutdown dunder before backup audit");

        let copy_before = must(
            std::fs::read(&pre_withdraw_copy),
            "read pre-withdrawal copy before audit",
        );
        let backup_report = must(
            run_audit(
                &config,
                Some(&pre_withdraw_copy),
                Some(&audit_macaroon_path),
            )
            .await,
            "run audit on pre-withdrawal copy",
        );
        let copy_after = must(
            std::fs::read(&pre_withdraw_copy),
            "read pre-withdrawal copy after audit",
        );
        assert_eq!(
            copy_before, copy_after,
            "audit must leave the database file byte-for-byte unchanged"
        );
        assert!(
            !temp_dir.path().join("pre-withdraw.db.lock").exists(),
            "audit must not create a .lock file"
        );

        assert_eq!(backup_report.exit_code(), EXIT_CODE_NEEDS_PERSON);
        assert!(backup_report.needs_person());
        assert_eq!(backup_report.wallets.len(), 1);
        let stale_alice = &backup_report.wallets[0];
        assert_eq!(stale_alice.pubkey, alice_pubkey);
        assert_eq!(stale_alice.alias.as_deref(), Some("alice1"));
        assert_eq!(stale_alice.received_final_msat, 30_000);
        assert_eq!(stale_alice.paid_out_msat, 20_000);
        assert_eq!(stale_alice.owed_by_lnd_msat, 10_000);
        assert_eq!(stale_alice.db_balance_msat, 30_000);
        assert_eq!(stale_alice.difference_msat, -20_000);

        assert_eq!(
            backup_report.mismatches.len(),
            1,
            "expected exactly 1 mismatch on pre-withdrawal copy: {:?}",
            backup_report.mismatches
        );
        assert_eq!(
            backup_report.mismatches[0].kind,
            AuditMismatchKind::LndPaymentMissingWithdrawalRow
        );
        assert_eq!(backup_report.mismatches[0].payment_hash, withdraw_hash_hex);
        let backup_text = backup_report.format_plain_text();
        assert!(
            backup_text.contains("Result: NEEDS_PERSON")
                && backup_text.contains(&withdraw_hash_hex)
                && backup_text.contains("-20000"),
            "backup report:\n{backup_text}"
        );

        cluster
    })
    .await;
}
