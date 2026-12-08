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
