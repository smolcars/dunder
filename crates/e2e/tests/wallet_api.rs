use std::time::Duration;

use dunder::{App, AppHandle};
use dunder_e2e::{
    AcceptAction, AutoChannelAcceptor, TempDir, dunder_lnd_node, sign_wallet_request,
    wallet_lnd_node, with_cluster, write_dunder_config,
};
use lnd_grpc_rust::LndClient;
use lnd_grpc_rust::lnrpc::invoice::InvoiceState;
use lnd_grpc_rust::lnrpc::payment::PaymentStatus;
use lnd_grpc_rust::lnrpc::{
    AddressType, EstimateFeeRequest, ListInvoiceRequest, NewAddressRequest, PaymentHash,
};
use lnd_grpc_rust::routerrpc::SendPaymentRequest;
use reqwest::Client;
use serde_json::{Value, json};
use spawn_lnd::NodeConfig;

async fn db_request_count(app: &AppHandle) -> Result<i64, dunder::db::DbError> {
    app.db()
        .call(|conn| {
            let count: i64 =
                conn.query_row("SELECT COUNT(*) FROM channel_request", [], |row| row.get(0))?;
            Ok(count)
        })
        .await
}

async fn lnd_invoice_count(
    dunder_lnd: &mut LndClient,
) -> Result<usize, lnd_grpc_rust::LndClientError> {
    Ok(dunder_lnd
        .lightning()
        .list_invoices(ListInvoiceRequest {
            pending_only: false,
            num_max_invoices: 100,
            ..Default::default()
        })
        .await?
        .into_inner()
        .invoices
        .len())
}

/// Runs the wallet API end-to-end scenario on one shared 3-node regtest cluster:
/// - `dunder`: Dunder's lnd node (`--store-final-htlc-resolutions`), funded on-chain.
/// - `wallet`: Blixt-like wallet node connected to `dunder` as a peer with no channel.
/// - `payer`: Lightning payer node with a confirmed channel to `dunder`.
#[tokio::test]
async fn wallet_api_register_purchase_settle_and_reject_bad_requests() {
    let nodes = [
        dunder_lnd_node("dunder"),
        wallet_lnd_node("wallet"),
        NodeConfig::new("payer"),
    ];

    with_cluster(nodes, |cluster| async move {
        let temp_dir = TempDir::new("wallet-api").expect("create temp dir");

        // Fund Dunder (to cover channel capacities + fees) and payer (to open a channel to Dunder).
        cluster
            .fund_nodes(["dunder", "payer"])
            .await
            .expect("fund dunder and payer");
        cluster
            .open_channel_with_amount("payer", "dunder", 500_000)
            .await
            .expect("open confirmed payer -> dunder channel");

        let dunder_pubkey = cluster
            .node("dunder")
            .expect("dunder node")
            .lnd()
            .public_key
            .clone();
        let wallet_pubkey = cluster
            .node("wallet")
            .expect("wallet node")
            .lnd()
            .public_key
            .clone();
        let payer_pubkey = cluster
            .node("payer")
            .expect("payer node")
            .lnd()
            .public_key
            .clone();

        let (config, _config_path) =
            write_dunder_config(&cluster, "dunder", temp_dir.path()).expect("write dunder config");
        let app = App::start(config.clone()).await.expect("start dunder");
        let base_url = format!("http://{}", app.listen_addr());

        let clients = cluster.connect_nodes().await.expect("connect lnd clients");
        let mut dunder_lnd = clients.get_cloned("dunder").expect("dunder client");
        let mut wallet_lnd = clients.get_cloned("wallet").expect("wallet client");
        let mut payer_lnd = clients.get_cloned("payer").expect("payer client");
        let wallet_acceptor =
            AutoChannelAcceptor::start(wallet_lnd.clone(), AcceptAction::Accept)
                .await
                .expect("start wallet channel acceptor");

        let http = Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .expect("build reqwest client");

        // --- Public GET endpoints & CORS checks ---
        let info_resp = http
            .get(format!("{base_url}/api/v1/info"))
            .send()
            .await
            .expect("GET /api/v1/info");
        assert_eq!(info_resp.status(), 200);
        assert_eq!(
            info_resp
                .headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );
        let info_body: Value = info_resp.json().await.expect("parse info JSON");
        assert_eq!(info_body["status"], "OK");
        assert_eq!(info_body["identityPubkey"], dunder_pubkey);
        assert!(
            info_body["uri"]
                .as_str()
                .expect("uri string")
                .starts_with(&format!("{dunder_pubkey}@"))
        );

        let status_resp = http
            .get(format!("{base_url}/api/v1/service-status"))
            .send()
            .await
            .expect("GET /api/v1/service-status");
        assert_eq!(status_resp.status(), 200);
        let status_body: Value = status_resp.json().await.expect("parse service-status JSON");
        assert_eq!(status_body["status"], "OK");
        assert_eq!(status_body["receive"]["available"], true);
        assert_eq!(status_body["purchase"]["available"], true);
        assert!(status_body["receive"]["feeSat"].as_u64().is_some());
        assert!(status_body["purchase"]["onChainFeeSat"].as_u64().is_some());

        let fee_resp = http
            .get(format!("{base_url}/api/v1/estimate-fee?targetConf=6"))
            .send()
            .await
            .expect("GET /api/v1/estimate-fee");
        assert_eq!(fee_resp.status(), 200);
        let fee_body: Value = fee_resp.json().await.expect("parse estimate-fee JSON");
        assert_eq!(fee_body["status"], "OK");
        assert!(fee_body["feeSat"].as_u64().is_some());
        assert!(fee_body["feeRateSatPerVbyte"].as_u64().is_some());

        let bad_fee_resp = http
            .get(format!("{base_url}/api/v1/estimate-fee?targetConf=0"))
            .send()
            .await
            .expect("GET bad targetConf");
        assert_eq!(bad_fee_resp.status(), 400);

        // Preflight on /api/v1/ gets CORS; paths outside /api/v1/ never get CORS.
        let preflight = http
            .request(
                reqwest::Method::OPTIONS,
                format!("{base_url}/api/v1/register"),
            )
            .send()
            .await
            .expect("OPTIONS /api/v1/register");
        assert_eq!(preflight.status(), 200);
        assert_eq!(
            preflight
                .headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("*")
        );

        let admin_resp = http
            .get(format!("{base_url}/admin/requests"))
            .send()
            .await
            .expect("GET /admin/requests");
        assert_eq!(admin_resp.status(), 404);
        assert!(
            admin_resp
                .headers()
                .get("access-control-allow-origin")
                .is_none(),
            "non-/api/v1/ paths must never carry CORS headers"
        );

        // Oversize payload (> 16 KiB) is rejected with 413 without creating rows or invoices.
        let oversize = "a".repeat(20 * 1024);
        let oversize_resp = http
            .post(format!("{base_url}/api/v1/register"))
            .body(oversize)
            .send()
            .await
            .expect("POST oversize body");
        assert_eq!(oversize_resp.status(), 413);

        // --- Bad case 1: Wallet not connected to Dunder's node ---
        let disconnected_body = sign_wallet_request(
            &mut wallet_lnd,
            &wallet_pubkey,
            "/api/v1/register",
            json!({ "amountSat": 100_000 }),
        )
        .await
        .expect("sign disconnected");
        let disconnected_resp = http
            .post(format!("{base_url}/api/v1/register"))
            .json(&disconnected_body)
            .send()
            .await
            .expect("POST register while disconnected");
        assert_eq!(disconnected_resp.status(), 400);
        let disconnected_json: Value = disconnected_resp
            .json()
            .await
            .expect("parse disconnected error");
        assert_eq!(disconnected_json["code"], "PEER_NOT_CONNECTED");
        assert_eq!(db_request_count(&app).await.expect("db count"), 0);
        assert_eq!(
            lnd_invoice_count(&mut dunder_lnd).await.expect("lnd count"),
            0
        );

        // Connect wallet as a peer with no channel.
        cluster
            .connect_peer("wallet", "dunder")
            .await
            .expect("connect wallet peer to dunder");

        // --- Good case 1: Wallet registers (Product A) ---
        let register_amount_sat = 100_000u64;
        let register_body = sign_wallet_request(
            &mut wallet_lnd,
            &wallet_pubkey,
            "/api/v1/register",
            json!({
                "amountSat": register_amount_sat,
                "description": "e2e receive test"
            }),
        )
        .await
        .expect("sign register request");

        let reg_resp = http
            .post(format!("{base_url}/api/v1/register"))
            .json(&register_body)
            .send()
            .await
            .expect("POST /api/v1/register");
        assert_eq!(reg_resp.status(), 200);
        let reg_json: Value = reg_resp.json().await.expect("parse register response");
        assert_eq!(reg_json["status"], "OK");

        let reg_payment_request = reg_json["paymentRequest"]
            .as_str()
            .expect("paymentRequest")
            .to_string();
        let reg_payment_hash = reg_json["paymentHash"]
            .as_str()
            .expect("paymentHash")
            .to_string();
        let reg_invoice_amount_msat = reg_json["invoiceAmountMsat"]
            .as_i64()
            .expect("invoiceAmountMsat");
        let reg_fee_sat = reg_json["feeSat"].as_u64().expect("feeSat");
        let reg_capacity_sat = reg_json["capacitySat"].as_i64().expect("capacitySat");
        let reg_push_sat = reg_json["pushSat"].as_i64().expect("pushSat");
        let reg_expires_at = reg_json["expiresAt"].as_i64().expect("expiresAt");

        assert_eq!(reg_invoice_amount_msat, (register_amount_sat * 1000) as i64);
        assert_eq!(reg_capacity_sat, 1_010_000);
        assert_eq!(reg_push_sat, (register_amount_sat - reg_fee_sat) as i64);
        assert!(reg_push_sat > 0);
        assert_eq!(db_request_count(&app).await.expect("db count"), 1);
        assert_eq!(
            lnd_invoice_count(&mut dunder_lnd).await.expect("lnd count"),
            1
        );

        // --- Bad case 2: Exact same signed body replayed immediately ---
        let replay_resp = http
            .post(format!("{base_url}/api/v1/register"))
            .json(&register_body)
            .send()
            .await
            .expect("POST replayed register");
        assert_eq!(replay_resp.status(), 409);
        let replay_json: Value = replay_resp.json().await.expect("parse replay error");
        assert_eq!(replay_json["status"], "ERROR");
        assert_eq!(replay_json["code"], "REPLAYED_REQUEST");
        assert_eq!(db_request_count(&app).await.expect("db count"), 1);
        assert_eq!(
            lnd_invoice_count(&mut dunder_lnd).await.expect("lnd count"),
            1
        );

        // Verify the stored database row and check-status agree (and preimage is never exposed).
        let reg_hash_for_db = reg_payment_hash.clone();
        let db_row = app
            .db()
            .call(move |conn| {
                let row = conn.query_row(
                    "SELECT kind, pubkey, invoice, lnd_add_index, invoice_amount_msat, fee_msat, capacity_sat, push_sat, state, expires_at
                     FROM channel_request
                     WHERE payment_hash = ?1",
                    [reg_hash_for_db],
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, Option<i64>>(3)?,
                            row.get::<_, i64>(4)?,
                            row.get::<_, i64>(5)?,
                            row.get::<_, i64>(6)?,
                            row.get::<_, i64>(7)?,
                            row.get::<_, String>(8)?,
                            row.get::<_, i64>(9)?,
                        ))
                    },
                )?;
                Ok(row)
            })
            .await
            .expect("query channel_request row");
        assert_eq!(db_row.0, "receive");
        assert_eq!(db_row.1, wallet_pubkey);
        assert_eq!(db_row.2.as_deref(), Some(reg_payment_request.as_str()));
        assert!(db_row.3.is_some_and(|idx| idx > 0));
        assert_eq!(db_row.4, reg_invoice_amount_msat);
        assert_eq!(db_row.5, (reg_fee_sat * 1000) as i64);
        assert_eq!(db_row.6, reg_capacity_sat);
        assert_eq!(db_row.7, reg_push_sat);
        assert_eq!(db_row.8, "registered");
        assert_eq!(db_row.9, reg_expires_at);

        // Another wallet (payer) sees none of wallet's rows.
        let payer_check = sign_wallet_request(
            &mut payer_lnd,
            &payer_pubkey,
            "/api/v1/check-status",
            json!({}),
        )
        .await
        .expect("sign payer check-status");
        let payer_check_resp = http
            .post(format!("{base_url}/api/v1/check-status"))
            .json(&payer_check)
            .send()
            .await
            .expect("POST /api/v1/check-status as payer");
        assert_eq!(payer_check_resp.status(), 200);
        let payer_check_json: Value = payer_check_resp.json().await.expect("parse payer status");
        assert_eq!(
            payer_check_json["requests"]
                .as_array()
                .expect("payer requests")
                .len(),
            0
        );

        // --- Good case 2: Wallet purchases a channel (Product B) ---
        let purchase_capacity_sat = 200_000u64;
        let purchase_body = sign_wallet_request(
            &mut wallet_lnd,
            &wallet_pubkey,
            "/api/v1/purchase",
            json!({ "capacitySat": purchase_capacity_sat }),
        )
        .await
        .expect("sign purchase");
        let pur_resp = http
            .post(format!("{base_url}/api/v1/purchase"))
            .json(&purchase_body)
            .send()
            .await
            .expect("POST /api/v1/purchase");
        assert_eq!(pur_resp.status(), 200);
        let pur_json: Value = pur_resp.json().await.expect("parse purchase JSON");
        assert_eq!(pur_json["status"], "OK");
        let pur_fee_sat = pur_json["feeSat"].as_u64().expect("purchase feeSat");
        let pur_invoice_msat = pur_json["invoiceAmountMsat"]
            .as_i64()
            .expect("purchase invoiceAmountMsat");
        let pur_hash = pur_json["paymentHash"]
            .as_str()
            .expect("purchase paymentHash");
        assert!(config.purchase.base_fee_sat > 0);
        assert!(config.purchase.fee_rate_ppm > 0);
        let expected_ppm_fee_sat = u64::try_from(
            (u128::from(purchase_capacity_sat) * u128::from(config.purchase.fee_rate_ppm))
                .div_ceil(1_000_000),
        )
        .expect("ppm fee fits in u64");
        // The price is checked against an estimate taken straight from lnd, not from
        // Dunder: a price that left out or shrank any of its three parts would differ.
        let estimate_address = dunder_lnd
            .lightning()
            .new_address(NewAddressRequest {
                r#type: AddressType::UnusedTaprootPubkey as i32,
                ..Default::default()
            })
            .await
            .expect("NewAddress")
            .into_inner()
            .address;
        let lnd_estimate = dunder_lnd
            .lightning()
            .estimate_fee(EstimateFeeRequest {
                addr_to_amount: [(estimate_address, purchase_capacity_sat as i64)].into(),
                target_conf: 1,
                min_confs: 1,
                spend_unconfirmed: false,
                ..Default::default()
            })
            .await
            .expect("EstimateFee")
            .into_inner();
        // Dunder prices the open at one sat/vbyte above lnd's estimate, the rate it opens at.
        let lnd_fee_sat = dunder::fees::open_fee_from_estimate(dunder::fees::FeeEstimate {
            fee_sat: u64::try_from(lnd_estimate.fee_sat).expect("fee_sat"),
            fee_rate_sat_per_vbyte: lnd_estimate.sat_per_vbyte,
        })
        .expect("usable estimate")
        .fee_sat;
        assert!(lnd_fee_sat > 0 && lnd_fee_sat <= config.on_chain_fee.max_fee_sat);
        assert_eq!(config.on_chain_fee.user_fee_percent, 100);
        assert_eq!(
            pur_fee_sat,
            lnd_fee_sat + config.purchase.base_fee_sat + expected_ppm_fee_sat,
            "price must be the on-chain fee ({lnd_fee_sat}) + base fee + size fee"
        );
        assert_eq!(pur_invoice_msat, (pur_fee_sat * 1000) as i64);
        assert_eq!(pur_json["capacitySat"], purchase_capacity_sat as i64);
        assert_eq!(pur_json["pushSat"], 0);

        let pur_inv = dunder_lnd
            .lightning()
            .lookup_invoice(PaymentHash {
                r_hash: dunder::hex::decode(pur_hash).expect("decode purchase hash"),
                ..Default::default()
            })
            .await
            .expect("LookupInvoice purchase")
            .into_inner();
        assert_eq!(pur_inv.state, InvoiceState::Open as i32);
        assert_eq!(pur_inv.value_msat, (pur_fee_sat * 1000) as i64);

        let rows_before_bad = db_request_count(&app).await.expect("db count");
        let invoices_before_bad = lnd_invoice_count(&mut dunder_lnd).await.expect("lnd count");
        assert_eq!(rows_before_bad, 2);
        assert_eq!(invoices_before_bad, 2);

        // --- Bad case 3: Signed by payer, claiming wallet's pubkey ---
        let forged_body = sign_wallet_request(
            &mut payer_lnd,
            &wallet_pubkey,
            "/api/v1/register",
            json!({ "amountSat": 100_000 }),
        )
        .await
        .expect("sign forged");
        let forged_resp = http
            .post(format!("{base_url}/api/v1/register"))
            .json(&forged_body)
            .send()
            .await
            .expect("POST forged request");
        assert_eq!(forged_resp.status(), 401);
        let forged_json: Value = forged_resp.json().await.expect("parse forged error");
        assert_eq!(forged_json["code"], "INVALID_SIGNATURE");
        assert_eq!(db_request_count(&app).await.expect("db count"), rows_before_bad);
        assert_eq!(
            lnd_invoice_count(&mut dunder_lnd).await.expect("lnd count"),
            invoices_before_bad
        );

        // --- Bad case 4: Malformed non-zbase32 signature ---
        let mut garbage_sig_body = sign_wallet_request(
            &mut wallet_lnd,
            &wallet_pubkey,
            "/api/v1/register",
            json!({ "amountSat": 100_000 }),
        )
        .await
        .expect("sign garbage");
        garbage_sig_body["signature"] = json!("not-a-valid-zbase32-signature!!!");
        let garbage_resp = http
            .post(format!("{base_url}/api/v1/register"))
            .json(&garbage_sig_body)
            .send()
            .await
            .expect("POST garbage signature");
        assert_eq!(garbage_resp.status(), 401);
        let garbage_json: Value = garbage_resp.json().await.expect("parse garbage sig error");
        assert_eq!(garbage_json["code"], "INVALID_SIGNATURE");
        assert_eq!(db_request_count(&app).await.expect("db count"), rows_before_bad);
        assert_eq!(
            lnd_invoice_count(&mut dunder_lnd).await.expect("lnd count"),
            invoices_before_bad
        );

        // --- Bad case 5: Message signed for /api/v1/register posted to /api/v1/purchase ---
        let wrong_ep_body = sign_wallet_request(
            &mut wallet_lnd,
            &wallet_pubkey,
            "/api/v1/register",
            json!({ "amountSat": 100_000 }),
        )
        .await
        .expect("sign wrong endpoint");
        let wrong_ep_resp = http
            .post(format!("{base_url}/api/v1/purchase"))
            .json(&wrong_ep_body)
            .send()
            .await
            .expect("POST wrong endpoint");
        assert_eq!(wrong_ep_resp.status(), 400);
        let wrong_ep_json: Value = wrong_ep_resp.json().await.expect("parse wrong endpoint");
        assert_eq!(wrong_ep_json["code"], "INVALID_ENDPOINT");
        assert_eq!(db_request_count(&app).await.expect("db count"), rows_before_bad);
        assert_eq!(
            lnd_invoice_count(&mut dunder_lnd).await.expect("lnd count"),
            invoices_before_bad
        );

        // --- Payer pays the registered hold invoice; Dunder settles it ---
        let mut payer_stream = payer_lnd
            .router()
            .send_payment_v2(SendPaymentRequest {
                payment_request: reg_payment_request.clone(),
                timeout_seconds: 60,
                fee_limit_sat: 10_000,
                ..Default::default()
            })
            .await
            .expect("start SendPaymentV2")
            .into_inner();

        let pay_status = tokio::time::timeout(Duration::from_secs(20), async {
            while let Some(update) = payer_stream.message().await.expect("payment stream message") {
                if update.status == PaymentStatus::Succeeded as i32
                    || update.status == PaymentStatus::Failed as i32
                {
                    return Some(update.status);
                }
            }
            None
        })
        .await
        .expect("timed out waiting for payment to settle");
        assert_eq!(pay_status, Some(PaymentStatus::Succeeded as i32));

        // Wait for Dunder's DB row to advance through `settled` to `opened` with a channel point.
        let reg_hash_for_poll = reg_payment_hash.clone();
        let (amount_paid_msat, opened_channel_point) = tokio::time::timeout(Duration::from_secs(20), async {
            loop {
                let hash = reg_hash_for_poll.clone();
                let (state, paid, cp): (String, Option<i64>, Option<String>) = app
                    .db()
                    .call(move |conn| {
                        Ok(conn.query_row(
                            "SELECT state, amount_paid_msat, channel_point FROM channel_request WHERE payment_hash = ?1",
                            [hash],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                        )?)
                    })
                    .await
                    .expect("query state");
                if state == "opened" {
                    return (paid, cp);
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("timed out waiting for request row to reach opened");
        assert_eq!(amount_paid_msat, Some(reg_invoice_amount_msat));
        let opened_channel_point =
            opened_channel_point.expect("opened request must store channel_point");

        // Verify check-status reports `opened` with the channel point and never exposes preimage.
        let check_body = sign_wallet_request(
            &mut wallet_lnd,
            &wallet_pubkey,
            "/api/v1/check-status",
            json!({}),
        )
        .await
        .expect("sign check-status");
        let check_resp = http
            .post(format!("{base_url}/api/v1/check-status"))
            .json(&check_body)
            .send()
            .await
            .expect("POST /api/v1/check-status");
        assert_eq!(check_resp.status(), 200);
        let check_json: Value = check_resp.json().await.expect("parse check-status JSON");
        assert_eq!(check_json["status"], "OK");
        let reqs = check_json["requests"].as_array().expect("requests array");
        assert_eq!(reqs.len(), 2);
        let reg_item = reqs
            .iter()
            .find(|item| item["paymentHash"] == reg_payment_hash)
            .expect("registered request present in check-status");
        assert_eq!(reg_item["kind"], "receive");
        assert_eq!(reg_item["state"], "opened");
        assert_eq!(reg_item["invoiceAmountMsat"], reg_invoice_amount_msat);
        assert_eq!(reg_item["feeMsat"], (reg_fee_sat * 1000) as i64);
        assert_eq!(reg_item["capacitySat"], reg_capacity_sat);
        assert_eq!(reg_item["pushSat"], reg_push_sat);
        assert_eq!(reg_item["expiresAt"], reg_expires_at);
        assert_eq!(reg_item["paymentRequest"], reg_payment_request);
        assert_eq!(reg_item["channelPoint"], opened_channel_point);
        assert!(reg_item.get("preimage").is_none());

        wallet_acceptor.stop().await;
        app.shutdown().await.expect("clean dunder shutdown");
        cluster
    })
    .await;
}
