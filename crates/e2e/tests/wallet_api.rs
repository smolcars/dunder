use std::path::Path;
use std::time::Duration;

use dunder::channels::ChannelTimings;
use dunder::config::Config;
use dunder::db::{
    FailureKind, HtlcResolution, OpenAttemptState, RequestKind, RequestState, TransitionDetails,
};
use dunder::{App, AppHandle};
use dunder_e2e::{
    AcceptAction, AutoChannelAcceptor, TempDir, TestCluster, dunder_lnd_node, fast_payment_timings,
    sign_wallet_request, wallet_lnd_node, with_cluster, write_dunder_config,
};
use lnd_grpc_rust::LndClient;
use lnd_grpc_rust::lnrpc::invoice::InvoiceState;
use lnd_grpc_rust::lnrpc::payment::PaymentStatus;
use lnd_grpc_rust::lnrpc::{
    AddressType, DisconnectPeerRequest, EstimateFeeRequest, GetInfoRequest, ListChannelsRequest,
    ListInvoiceRequest, ListPeersRequest, NewAddressRequest, PaymentHash, PendingChannelsRequest,
    WalletBalanceRequest,
};
use lnd_grpc_rust::routerrpc::SendPaymentRequest;
use openssl::bn::BigNumContext;
use openssl::ec::{EcGroup, EcKey, PointConversionForm};
use openssl::ecdsa::EcdsaSig;
use openssl::nid::Nid;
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

        // Fund Dunder with multiple confirmed UTXOs (to cover several channel opens without
        // waiting on unconfirmed change) and payer (to open a channel to Dunder).
        cluster
            .fund_nodes_with_amount(["dunder", "dunder", "dunder", "dunder", "payer"], 0.1)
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

        let (mut config, _config_path) = write_dunder_config(&cluster, "dunder", temp_dir.path())
            .await
            .expect("write dunder config");
        // Trust loopback so the admin login scenario can exercise X-Forwarded-Proto: https.
        config.limits.trusted_proxies = vec!["127.0.0.1".to_string()];
        let channel_timings = ChannelTimings {
            poll_interval: Duration::from_millis(50),
            ..ChannelTimings::default()
        };
        let app =
            App::start_with_timings(config.clone(), channel_timings, fast_payment_timings())
                .await
                .expect("start dunder");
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

        // --- Admin LNURL-auth login, session, cross-site, and read-only API scenario ---
        let (admin_priv, admin_pubkey) = Box::pin(run_admin_api_scenario(
            &http,
            &base_url,
            Path::new(&config.database_path),
            &mut dunder_lnd,
            &reg_payment_hash,
            &opened_channel_point,
        ))
        .await
        .expect("admin API scenario");

        // --- M6b Admin actions scenario: runtime pause/resume, refund, and audit log ---
        let app = Box::pin(run_admin_actions_scenario(
            &cluster,
            &config,
            channel_timings,
            app,
            &http,
            &mut dunder_lnd,
            &mut wallet_lnd,
            &mut payer_lnd,
            &wallet_pubkey,
            &admin_priv,
            &admin_pubkey,
        ))
        .await
        .expect("admin actions scenario");

        wallet_acceptor.stop().await;
        app.shutdown().await.expect("clean dunder shutdown");
        cluster
    })
    .await;
}

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn generate_secp256k1_keypair() -> TestResult<(EcKey<openssl::pkey::Private>, String)> {
    let group = EcGroup::from_curve_name(Nid::SECP256K1)?;
    let key = EcKey::generate(&group)?;
    let mut ctx = BigNumContext::new()?;
    let pub_bytes = key
        .public_key()
        .to_bytes(&group, PointConversionForm::COMPRESSED, &mut ctx)?;
    Ok((key, dunder::hex::encode(&pub_bytes)))
}

fn sign_k1_der_hex(key: &EcKey<openssl::pkey::Private>, k1_hex: &str) -> TestResult<String> {
    let k1_bytes = dunder::hex::decode(k1_hex)?;
    let sig = EcdsaSig::sign(&k1_bytes, key)?;
    Ok(dunder::hex::encode(&sig.to_der()?))
}

async fn run_admin_api_scenario(
    http: &Client,
    base_url: &str,
    db_path: &Path,
    dunder_lnd: &mut LndClient,
    opened_payment_hash: &str,
    opened_channel_point: &str,
) -> TestResult<(EcKey<openssl::pkey::Private>, String)> {
    let origin = "https://dunder.test";
    let (admin_priv, admin_pubkey) = generate_secp256k1_keypair()?;
    let (stranger_priv, stranger_pubkey) = generate_secp256k1_keypair()?;
    let (_second_priv, second_pubkey) = generate_secp256k1_keypair()?;

    // Unauthenticated requests (no cookie and made-up cookie) are refused.
    let no_cookie_resp = http
        .get(format!("{base_url}/admin/api/requests"))
        .header("x-forwarded-proto", "https")
        .send()
        .await?;
    assert_eq!(no_cookie_resp.status(), 401);
    assert_eq!(
        no_cookie_resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    assert!(
        no_cookie_resp
            .headers()
            .get("access-control-allow-origin")
            .is_none()
    );

    let fake_cookie = format!("{}={}", dunder::admin::SESSION_COOKIE_NAME, "cd".repeat(32));
    let fake_cookie_resp = http
        .get(format!("{base_url}/admin/api/requests"))
        .header("x-forwarded-proto", "https")
        .header("cookie", &fake_cookie)
        .send()
        .await?;
    assert_eq!(fake_cookie_resp.status(), 401);

    let unauth_node_resp = http
        .get(format!("{base_url}/admin/api/node"))
        .header("x-forwarded-proto", "https")
        .send()
        .await?;
    assert_eq!(unauth_node_resp.status(), 401);

    let unauth_stats_resp = http
        .get(format!("{base_url}/admin/api/stats/daily"))
        .header("x-forwarded-proto", "https")
        .send()
        .await?;
    assert_eq!(unauth_stats_resp.status(), 401);

    // With no dashboard configured, /admin and /admin/ return 404 as before.
    let no_dash_root = http.get(format!("{base_url}/admin")).send().await?;
    assert_eq!(no_dash_root.status(), 404);
    let no_dash_slash = http.get(format!("{base_url}/admin/")).send().await?;
    assert_eq!(no_dash_slash.status(), 404);

    // Add first admin via CLI helper while Dunder is running and holding the database lock.
    dunder::admin::cli_add_admin(db_path, &admin_pubkey, "Primary Operator")?;

    // --- Bad case: non-admin wallet signs k1 -> callback refused, completing login fails ---
    let bad_start: Value = http
        .post(format!("{base_url}/admin/api/login/start"))
        .header("origin", origin)
        .header("x-forwarded-proto", "https")
        .json(&json!({}))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(bad_start["status"], "OK");
    let bad_k1 = bad_start["k1"].as_str().ok_or("missing bad k1")?;
    let bad_token = bad_start["token"].as_str().ok_or("missing bad token")?;
    let bad_sig = sign_k1_der_hex(&stranger_priv, bad_k1)?;

    let stranger_cb = http
        .get(format!(
            "{base_url}/admin/api/login?tag=login&k1={bad_k1}&action=login&sig={bad_sig}&key={stranger_pubkey}"
        ))
        .header("x-forwarded-proto", "https")
        .send()
        .await?;
    assert_eq!(stranger_cb.status(), 400);
    let stranger_cb_json: Value = stranger_cb.json().await?;
    assert_eq!(stranger_cb_json["status"], "ERROR");
    assert!(
        stranger_cb_json["reason"]
            .as_str()
            .ok_or("missing stranger reason")?
            .contains(&stranger_pubkey),
        "non-admin rejection must name the verified key for bootstrap discovery"
    );

    // Completing that login stays pending (no cookie set).
    let stranger_complete = http
        .post(format!("{base_url}/admin/api/login/complete"))
        .header("origin", origin)
        .header("x-forwarded-proto", "https")
        .json(&json!({ "token": bad_token, "k1": bad_k1 }))
        .send()
        .await?;
    assert_eq!(stranger_complete.status(), 200);
    assert!(stranger_complete.headers().get("set-cookie").is_none());
    let stranger_complete_json: Value = stranger_complete.json().await?;
    assert_eq!(stranger_complete_json["state"], "pending");

    // --- Good case: admin starts login, wallet signs k1, browser completes over HTTPS ---
    let start_resp = http
        .post(format!("{base_url}/admin/api/login/start"))
        .header("origin", origin)
        .header("x-forwarded-proto", "https")
        .json(&json!({}))
        .send()
        .await?;
    assert_eq!(start_resp.status(), 200);
    assert_eq!(
        start_resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let start_json: Value = start_resp.json().await?;
    assert_eq!(start_json["status"], "OK");
    let lnurl = start_json["lnurl"].as_str().ok_or("missing lnurl")?;
    let k1 = start_json["k1"].as_str().ok_or("missing k1")?;
    let token = start_json["token"].as_str().ok_or("missing token")?;
    assert!(lnurl.starts_with("lnurl1"));
    assert_eq!(k1.len(), 64);
    assert_eq!(token.len(), 64);
    assert_eq!(start_json["expiresInSecs"], 300);

    // Bad case: the admin's valid signature over a k1 that this Dunder did not issue (here
    // the real one with its last byte changed) is refused, with the generic reason.
    let last_digit = if k1.ends_with('0') { '1' } else { '0' };
    let foreign_k1 = format!("{}{last_digit}", &k1[..63]);
    let foreign_sig = sign_k1_der_hex(&admin_priv, &foreign_k1)?;
    let foreign_cb_resp = http
        .get(format!(
            "{base_url}/admin/api/login?tag=login&k1={foreign_k1}&action=login&sig={foreign_sig}&key={admin_pubkey}"
        ))
        .header("x-forwarded-proto", "https")
        .send()
        .await?;
    assert_eq!(foreign_cb_resp.status(), 400);
    let foreign_cb_json: Value = foreign_cb_resp.json().await?;
    assert_eq!(foreign_cb_json["status"], "ERROR");

    // Wallet callback with admin's secp256k1 signature succeeds once.
    let admin_sig = sign_k1_der_hex(&admin_priv, k1)?;
    let cb_resp = http
        .get(format!(
            "{base_url}/admin/api/login?tag=login&k1={k1}&action=login&sig={admin_sig}&key={admin_pubkey}"
        ))
        .header("x-forwarded-proto", "https")
        .send()
        .await?;
    assert_eq!(cb_resp.status(), 200);
    let cb_json: Value = cb_resp.json().await?;
    assert_eq!(cb_json["status"], "OK");

    // Bad case: the same k1 cannot be used a second time, and gives the same generic reason
    // as a bad signature.
    let replay_cb_resp = http
        .get(format!(
            "{base_url}/admin/api/login?tag=login&k1={k1}&action=login&sig={admin_sig}&key={admin_pubkey}"
        ))
        .header("x-forwarded-proto", "https")
        .send()
        .await?;
    assert_eq!(replay_cb_resp.status(), 400);
    let replay_cb_json: Value = replay_cb_resp.json().await?;
    assert_eq!(replay_cb_json["status"], "ERROR");

    let bad_sig_cb_resp = http
        .get(format!(
            "{base_url}/admin/api/login?tag=login&k1={k1}&action=login&sig={bad_sig}&key={admin_pubkey}"
        ))
        .header("x-forwarded-proto", "https")
        .send()
        .await?;
    assert_eq!(bad_sig_cb_resp.status(), 400);
    let bad_sig_cb_json: Value = bad_sig_cb_resp.json().await?;
    assert_eq!(bad_sig_cb_json["reason"], replay_cb_json["reason"]);
    assert_eq!(foreign_cb_json["reason"], replay_cb_json["reason"]);

    // Bad case: someone who saw the QR code knows the approved k1 but not its token. The
    // token of another login is refused and does not use up the approval.
    let wrong_token_resp = http
        .post(format!("{base_url}/admin/api/login/complete"))
        .header("origin", origin)
        .header("x-forwarded-proto", "https")
        .json(&json!({ "token": bad_token, "k1": k1 }))
        .send()
        .await?;
    assert_eq!(wrong_token_resp.status(), 401);
    assert!(wrong_token_resp.headers().get("set-cookie").is_none());

    // Complete login over HTTPS via trusted proxy -> sets __Host- Secure HttpOnly SameSite=Strict cookie.
    let complete_resp = http
        .post(format!("{base_url}/admin/api/login/complete"))
        .header("origin", origin)
        .header("x-forwarded-proto", "https")
        .json(&json!({ "token": token, "k1": k1 }))
        .send()
        .await?;
    assert_eq!(complete_resp.status(), 200);
    let set_cookie = complete_resp
        .headers()
        .get("set-cookie")
        .ok_or("missing Set-Cookie header")?
        .to_str()?
        .to_string();
    assert!(set_cookie.starts_with("__Host-dunder_session="));
    assert!(set_cookie.contains("Path=/"));
    assert!(set_cookie.contains("HttpOnly"));
    assert!(set_cookie.contains("Secure"));
    assert!(set_cookie.contains("SameSite=Strict"));
    assert!(!set_cookie.contains("Domain="));
    let cookie_header = set_cookie
        .split(';')
        .next()
        .ok_or("missing cookie pair")?
        .to_string();

    let complete_json: Value = complete_resp.json().await?;
    assert_eq!(complete_json["status"], "OK");
    assert_eq!(complete_json["state"], "authenticated");
    assert_eq!(complete_json["admin"]["pubkey"], admin_pubkey);

    // Reusing the browser token after completion is refused.
    let reuse_tok_resp = http
        .post(format!("{base_url}/admin/api/login/complete"))
        .header("origin", origin)
        .header("x-forwarded-proto", "https")
        .json(&json!({ "token": token, "k1": k1 }))
        .send()
        .await?;
    assert_eq!(reuse_tok_resp.status(), 401);

    // Bad case: authenticated GET without X-Forwarded-Proto: https is refused.
    let no_https_get_resp = http
        .get(format!("{base_url}/admin/api/requests"))
        .header("cookie", &cookie_header)
        .send()
        .await?;
    assert_eq!(no_https_get_resp.status(), 403);
    let no_https_get_json: Value = no_https_get_resp.json().await?;
    assert_eq!(no_https_get_json["code"], "HTTPS_REQUIRED");

    // Bad case: authenticated GET with Sec-Fetch-Site: same-site (sibling subdomain) is refused.
    let same_site_get_resp = http
        .get(format!("{base_url}/admin/api/requests"))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-site")
        .header("cookie", &cookie_header)
        .send()
        .await?;
    assert_eq!(same_site_get_resp.status(), 403);

    // Authenticated GET /admin/api/session, /overview, /requests, /requests/<id>, /open-attempts, /pending-channels.
    let session_json: Value = http
        .get(format!("{base_url}/admin/api/session"))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-origin")
        .header("cookie", &cookie_header)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(session_json["status"], "OK");
    assert_eq!(session_json["admin"]["pubkey"], admin_pubkey);
    assert_eq!(session_json["admin"]["name"], "Primary Operator");

    let overview_json: Value = http
        .get(format!("{base_url}/admin/api/overview"))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-origin")
        .header("cookie", &cookie_header)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(overview_json["status"], "OK");
    assert_eq!(overview_json["channelOpeningEnabled"], true);
    assert_eq!(overview_json["channelOpeningConfigEnabled"], true);
    assert_eq!(overview_json["channelOpeningPaused"], false);
    assert_eq!(overview_json["requestsByState"]["opened"], 1);
    assert_eq!(overview_json["requestsByState"]["registered"], 1);
    assert_eq!(overview_json["owed"]["count"], 0);
    assert_eq!(overview_json["owed"]["receivePushSat"], 0);
    assert_eq!(overview_json["unknownOpenAttemptCount"], 0);

    let reqs_resp = http
        .get(format!("{base_url}/admin/api/requests"))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-origin")
        .header("cookie", &cookie_header)
        .send()
        .await?;
    assert_eq!(reqs_resp.status(), 200);
    assert_eq!(
        reqs_resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let reqs_json: Value = reqs_resp.json().await?;
    assert_eq!(reqs_json["status"], "OK");
    let reqs = reqs_json["requests"]
        .as_array()
        .ok_or("missing requests array")?;
    assert_eq!(reqs.len(), 2);
    let opened_req = reqs
        .iter()
        .find(|r| r["paymentHash"] == opened_payment_hash)
        .ok_or("opened request absent from admin list")?;
    assert_eq!(opened_req["state"], "opened");
    assert_eq!(opened_req["channelPoint"], opened_channel_point);
    assert!(opened_req.get("preimage").is_none());
    let opened_id = opened_req["id"]
        .as_i64()
        .ok_or("missing opened request id")?;

    let detail_json: Value = http
        .get(format!("{base_url}/admin/api/requests/{opened_id}"))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-origin")
        .header("cookie", &cookie_header)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(detail_json["status"], "OK");
    assert_eq!(detail_json["request"]["id"], opened_id);
    assert!(detail_json["request"].get("preimage").is_none());
    let htlcs = detail_json["htlcs"]
        .as_array()
        .ok_or("missing htlcs array")?;
    assert!(!htlcs.is_empty());
    assert_eq!(htlcs[0]["resolution"], "settled");
    assert_eq!(htlcs[0]["offchain"], true);
    assert_eq!(detail_json["htlcsTruncated"], false);
    let attempts = detail_json["openAttempts"]
        .as_array()
        .ok_or("missing openAttempts array")?;
    assert_eq!(attempts.len(), 1);
    assert_eq!(detail_json["openAttemptsTruncated"], false);
    assert_eq!(detail_json["actions"], json!([]));
    assert_eq!(detail_json["actionsTruncated"], false);
    let attempt_id = attempts[0]["id"].as_str().ok_or("missing attempt id")?;
    assert_eq!(attempts[0]["state"], "opened");

    let attempts_list: Value = http
        .get(format!(
            "{base_url}/admin/api/open-attempts?state=opened&limit=10"
        ))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-origin")
        .header("cookie", &cookie_header)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(attempts_list["status"], "OK");
    let listed_attempts = attempts_list["openAttempts"]
        .as_array()
        .ok_or("missing openAttempts list")?;
    assert_eq!(listed_attempts.len(), 1);
    assert_eq!(listed_attempts[0]["id"], attempt_id);

    let attempt_detail: Value = http
        .get(format!("{base_url}/admin/api/open-attempts/{attempt_id}"))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-origin")
        .header("cookie", &cookie_header)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(attempt_detail["status"], "OK");
    assert_eq!(attempt_detail["openAttempt"]["id"], attempt_id);
    assert_eq!(
        attempt_detail["openAttempt"]["channelPoint"],
        opened_channel_point
    );

    let pending_json: Value = http
        .get(format!("{base_url}/admin/api/pending-channels"))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-origin")
        .header("cookie", &cookie_header)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(pending_json["status"], "OK");
    assert_eq!(pending_json["lndAvailable"], true);

    // GET /admin/api/node matches what lnd itself reports for default account balance and GetInfo.
    let lnd_info = dunder_lnd
        .lightning()
        .get_info(GetInfoRequest {})
        .await?
        .into_inner();
    let lnd_wb = dunder_lnd
        .lightning()
        .wallet_balance(WalletBalanceRequest {
            account: "default".to_string(),
            min_confs: 1,
        })
        .await?
        .into_inner();
    let node_resp = http
        .get(format!("{base_url}/admin/api/node"))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-origin")
        .header("cookie", &cookie_header)
        .send()
        .await?;
    assert_eq!(node_resp.status(), 200);
    assert_eq!(
        node_resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let node_json: Value = node_resp.json().await?;
    assert_eq!(node_json["status"], "OK");
    assert_eq!(node_json["identityPubkey"], lnd_info.identity_pubkey);
    assert_eq!(node_json["alias"], lnd_info.alias);
    assert_eq!(node_json["version"], lnd_info.version);
    assert_eq!(node_json["syncedToChain"], lnd_info.synced_to_chain);
    assert_eq!(node_json["blockHeight"], lnd_info.block_height);
    assert_eq!(
        node_json["onChainBalance"]["confirmedSat"],
        lnd_wb.confirmed_balance
    );
    assert_eq!(
        node_json["onChainBalance"]["unconfirmedSat"],
        lnd_wb.unconfirmed_balance
    );
    assert_eq!(
        node_json["onChainBalance"]["anchorReserveSat"],
        lnd_wb.reserved_balance_anchor_chan
    );

    // GET /admin/api/stats/daily: invalid days rejected, valid days reports created & opened by kind.
    let bad_stats_resp = http
        .get(format!("{base_url}/admin/api/stats/daily?days=0"))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-origin")
        .header("cookie", &cookie_header)
        .send()
        .await?;
    assert_eq!(bad_stats_resp.status(), 400);
    let bad_stats_json: Value = bad_stats_resp.json().await?;
    assert_eq!(bad_stats_json["code"], "INVALID_REQUEST");

    let stats_resp = http
        .get(format!("{base_url}/admin/api/stats/daily?days=7"))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-origin")
        .header("cookie", &cookie_header)
        .send()
        .await?;
    assert_eq!(stats_resp.status(), 200);
    assert_eq!(
        stats_resp
            .headers()
            .get("cache-control")
            .and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let stats_json: Value = stats_resp.json().await?;
    assert_eq!(stats_json["status"], "OK");
    assert_eq!(stats_json["days"], 7);
    assert!(stats_json["generatedAt"].as_i64().is_some());
    let daily = stats_json["daily"]
        .as_array()
        .ok_or("missing daily array")?;
    assert_eq!(daily.len(), 7);
    let today_entry = daily.last().ok_or("missing today stats entry")?;
    let today_start = today_entry["dayStartUnix"]
        .as_i64()
        .ok_or("missing dayStartUnix")?;
    let all_created_today = reqs.iter().all(|r| {
        r["createdAt"]
            .as_i64()
            .is_some_and(|ts| ts >= today_start && ts < today_start + 86_400)
    });
    if all_created_today {
        assert_eq!(today_entry["requestsCreated"]["receive"], 1);
        assert_eq!(today_entry["requestsCreated"]["purchase"], 1);
        assert_eq!(today_entry["channelsOpened"]["receive"], 1);
        assert_eq!(today_entry["channelsOpened"]["purchase"], 0);
    } else {
        // Fallback if the test happened to straddle 00:00:00 UTC.
        let sum = |field: &str, kind: &str| -> u64 {
            daily
                .iter()
                .map(|d| d[field][kind].as_u64().unwrap_or(0))
                .sum()
        };
        assert_eq!(sum("requestsCreated", "receive"), 1);
        assert_eq!(sum("requestsCreated", "purchase"), 1);
        assert_eq!(sum("channelsOpened", "receive"), 1);
        assert_eq!(sum("channelsOpened", "purchase"), 0);
    }

    // Bad case: POST with another Origin (sibling subdomain) is refused despite valid cookie.
    let bad_origin_resp = http
        .post(format!("{base_url}/admin/api/admins"))
        .header("x-forwarded-proto", "https")
        .header("cookie", &cookie_header)
        .header("origin", "https://evil.dunder.test")
        .json(&json!({ "pubkey": second_pubkey, "name": "Evil" }))
        .send()
        .await?;
    assert_eq!(bad_origin_resp.status(), 403);

    // Good case: list admins, add a second admin via API, remove it, refuse deleting last admin.
    let admins_before: Value = http
        .get(format!("{base_url}/admin/api/admins"))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-origin")
        .header("cookie", &cookie_header)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(admins_before["admins"].as_array().map(Vec::len), Some(1));

    let add_second_resp = http
        .post(format!("{base_url}/admin/api/admins"))
        .header("x-forwarded-proto", "https")
        .header("cookie", &cookie_header)
        .header("origin", origin)
        .header("dunder-acting-admin", &admin_pubkey)
        .json(&json!({ "pubkey": second_pubkey, "name": "Second Operator" }))
        .send()
        .await?;
    assert_eq!(add_second_resp.status(), 200);

    let del_second_resp = http
        .delete(format!("{base_url}/admin/api/admins/{second_pubkey}"))
        .header("x-forwarded-proto", "https")
        .header("cookie", &cookie_header)
        .header("origin", origin)
        .header("content-type", "application/json")
        .header("dunder-acting-admin", &admin_pubkey)
        .send()
        .await?;
    assert_eq!(del_second_resp.status(), 200);

    let del_last_resp = http
        .delete(format!("{base_url}/admin/api/admins/{admin_pubkey}"))
        .header("x-forwarded-proto", "https")
        .header("cookie", &cookie_header)
        .header("origin", origin)
        .header("content-type", "application/json")
        .header("dunder-acting-admin", &admin_pubkey)
        .send()
        .await?;
    assert_eq!(del_last_resp.status(), 409);

    // Bad case: after the admin is removed (via CLI), the same session cookie is refused at once,
    // and remains refused even after the admin is added again (proving ON DELETE CASCADE deleted
    // the session rows).
    dunder::admin::cli_remove_admin(db_path, &admin_pubkey)?;
    let revoked_resp = http
        .get(format!("{base_url}/admin/api/requests"))
        .header("x-forwarded-proto", "https")
        .header("cookie", &cookie_header)
        .send()
        .await?;
    assert_eq!(revoked_resp.status(), 401);

    dunder::admin::cli_add_admin(db_path, &admin_pubkey, "Primary Operator")?;
    let revoked_after_readd_resp = http
        .get(format!("{base_url}/admin/api/requests"))
        .header("x-forwarded-proto", "https")
        .header("cookie", &cookie_header)
        .send()
        .await?;
    assert_eq!(revoked_after_readd_resp.status(), 401);

    // Good case: POST /admin/api/logout clears cookie with Max-Age=0 and deletes active session.
    let start2: Value = http
        .post(format!("{base_url}/admin/api/login/start"))
        .header("origin", origin)
        .header("x-forwarded-proto", "https")
        .json(&json!({}))
        .send()
        .await?
        .json()
        .await?;
    let k1_2 = start2["k1"].as_str().ok_or("missing k1_2")?;
    let tok_2 = start2["token"].as_str().ok_or("missing tok_2")?;
    let sig_2 = sign_k1_der_hex(&admin_priv, k1_2)?;
    let cb2 = http
        .get(format!(
            "{base_url}/admin/api/login?tag=login&k1={k1_2}&sig={sig_2}&key={admin_pubkey}"
        ))
        .header("x-forwarded-proto", "https")
        .send()
        .await?;
    assert_eq!(cb2.status(), 200);
    let comp2 = http
        .post(format!("{base_url}/admin/api/login/complete"))
        .header("origin", origin)
        .header("x-forwarded-proto", "https")
        .json(&json!({ "token": tok_2, "k1": k1_2 }))
        .send()
        .await?;
    assert_eq!(comp2.status(), 200);
    let cookie2 = comp2
        .headers()
        .get("set-cookie")
        .ok_or("missing Set-Cookie 2")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing cookie pair 2")?
        .to_string();

    let logout_resp = http
        .post(format!("{base_url}/admin/api/logout"))
        .header("x-forwarded-proto", "https")
        .header("cookie", &cookie2)
        .header("origin", origin)
        .json(&json!({}))
        .send()
        .await?;
    assert_eq!(logout_resp.status(), 200);
    let clear_cookie = logout_resp
        .headers()
        .get("set-cookie")
        .ok_or("missing logout Set-Cookie")?
        .to_str()?;
    assert!(clear_cookie.contains("Max-Age=0"));
    assert!(clear_cookie.contains("Secure"));

    let after_logout = http
        .get(format!("{base_url}/admin/api/session"))
        .header("x-forwarded-proto", "https")
        .header("cookie", &cookie2)
        .send()
        .await?;
    assert_eq!(after_logout.status(), 401);

    Ok((admin_priv, admin_pubkey))
}

async fn admin_login(
    http: &Client,
    base_url: &str,
    origin: &str,
    admin_priv: &EcKey<openssl::pkey::Private>,
    admin_pubkey: &str,
) -> TestResult<String> {
    let start: Value = http
        .post(format!("{base_url}/admin/api/login/start"))
        .header("origin", origin)
        .header("x-forwarded-proto", "https")
        .json(&json!({}))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(start["status"], "OK");
    let k1 = start["k1"].as_str().ok_or("missing k1")?;
    let token = start["token"].as_str().ok_or("missing token")?;
    let sig = sign_k1_der_hex(admin_priv, k1)?;

    let cb = http
        .get(format!(
            "{base_url}/admin/api/login?tag=login&k1={k1}&action=login&sig={sig}&key={admin_pubkey}"
        ))
        .header("x-forwarded-proto", "https")
        .send()
        .await?;
    assert_eq!(cb.status(), 200);

    let comp = http
        .post(format!("{base_url}/admin/api/login/complete"))
        .header("origin", origin)
        .header("x-forwarded-proto", "https")
        .json(&json!({ "token": token, "k1": k1 }))
        .send()
        .await?;
    assert_eq!(comp.status(), 200);
    let cookie = comp
        .headers()
        .get("set-cookie")
        .ok_or("missing Set-Cookie")?
        .to_str()?
        .split(';')
        .next()
        .ok_or("missing cookie pair")?
        .to_string();
    Ok(cookie)
}

async fn send_payment_to_completion(
    mut payer_lnd: LndClient,
    payment_request: String,
) -> Result<Option<i32>, lnd_grpc_rust::LndClientError> {
    let mut stream = payer_lnd
        .router()
        .send_payment_v2(SendPaymentRequest {
            payment_request,
            timeout_seconds: 60,
            fee_limit_sat: 10_000,
            ..Default::default()
        })
        .await?
        .into_inner();

    while let Some(update) = stream.message().await? {
        if update.status == PaymentStatus::Succeeded as i32
            || update.status == PaymentStatus::Failed as i32
        {
            return Ok(Some(update.status));
        }
    }
    Ok(None)
}

async fn dunder_onchain_total_sat(
    dunder_lnd: &mut LndClient,
) -> Result<i64, lnd_grpc_rust::LndClientError> {
    let wb = dunder_lnd
        .lightning()
        .wallet_balance(WalletBalanceRequest {
            account: "default".to_string(),
            min_confs: 1,
        })
        .await?
        .into_inner();
    Ok(wb.total_balance)
}

async fn peer_open_and_pending_channel_counts(
    dunder_lnd: &mut LndClient,
    peer_pubkey: &str,
) -> Result<(usize, usize), lnd_grpc_rust::LndClientError> {
    let open = dunder_lnd
        .lightning()
        .list_channels(ListChannelsRequest {
            active_only: false,
            ..Default::default()
        })
        .await?
        .into_inner()
        .channels
        .into_iter()
        .filter(|ch| ch.remote_pubkey == peer_pubkey)
        .count();
    let pending = dunder_lnd
        .lightning()
        .pending_channels(PendingChannelsRequest {
            include_raw_tx: false,
        })
        .await?
        .into_inner()
        .pending_open_channels
        .into_iter()
        .filter(|ch| {
            ch.channel
                .as_ref()
                .is_some_and(|c| c.remote_node_pub == peer_pubkey)
        })
        .count();
    Ok((open, pending))
}

#[allow(clippy::too_many_arguments)]
async fn run_admin_actions_scenario(
    cluster: &TestCluster,
    config: &Config,
    channel_timings: ChannelTimings,
    app: AppHandle,
    http: &Client,
    dunder_lnd: &mut LndClient,
    wallet_lnd: &mut LndClient,
    payer_lnd: &mut LndClient,
    wallet_pubkey: &str,
    admin_priv: &EcKey<openssl::pkey::Private>,
    admin_pubkey: &str,
) -> TestResult<AppHandle> {
    let origin = "https://dunder.test";
    let base_url = format!("http://{}", app.listen_addr());

    // 1. Wallet purchases a Product B channel while connected, then Dunder restarts after
    // recording `settling` while the wallet is offline, so the payment settles and becomes
    // final with no open attempt reserved yet.
    let pur1_body = sign_wallet_request(
        wallet_lnd,
        wallet_pubkey,
        "/api/v1/purchase",
        json!({ "capacitySat": 100_000 }),
    )
    .await?;
    let pur1_resp = http
        .post(format!("{base_url}/api/v1/purchase"))
        .json(&pur1_body)
        .send()
        .await?;
    assert_eq!(pur1_resp.status(), 200);
    let pur1_json: Value = pur1_resp.json().await?;
    assert_eq!(pur1_json["status"], "OK");
    assert_eq!(pur1_json["pushSat"], 0);
    let pur1_payreq = pur1_json["paymentRequest"]
        .as_str()
        .ok_or("missing pur1 paymentRequest")?
        .to_string();
    let pur1_hash = pur1_json["paymentHash"]
        .as_str()
        .ok_or("missing pur1 paymentHash")?
        .to_string();
    let pur1_hash_bytes = dunder::hex::decode(&pur1_hash)?;

    let pur1_id: i64 = {
        let h = pur1_hash.clone();
        app.db()
            .call(move |conn| {
                Ok(conn.query_row(
                    "SELECT id FROM channel_request WHERE payment_hash = ?1",
                    [h],
                    |row| row.get(0),
                )?)
            })
            .await?
    };

    // Stop Dunder while the invoice is open, pay it so lnd holds it (ACCEPTED), disconnect
    // the wallet, persist the `settling` decision (as after a crash before SettleInvoice),
    // and restart Dunder. Dunder settles the invoice and confirms finality while the wallet
    // is disconnected, leaving pur1 in `settled` with zero open attempts.
    app.shutdown().await?;

    let pay1_handle = tokio::spawn(send_payment_to_completion(payer_lnd.clone(), pur1_payreq));
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let inv = dunder_lnd
                .lightning()
                .lookup_invoice(PaymentHash {
                    r_hash: pur1_hash_bytes.clone(),
                    ..Default::default()
                })
                .await?
                .into_inner();
            if inv.state == InvoiceState::Accepted as i32 {
                return Ok::<_, lnd_grpc_rust::LndClientError>(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;

    dunder_lnd
        .lightning()
        .disconnect_peer(DisconnectPeerRequest {
            pub_key: wallet_pubkey.to_string(),
        })
        .await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let peers = dunder_lnd
                .lightning()
                .list_peers(ListPeersRequest { latest_error: true })
                .await?
                .into_inner()
                .peers;
            if !peers.iter().any(|p| p.pub_key == wallet_pubkey) {
                return Ok::<_, lnd_grpc_rust::LndClientError>(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;

    {
        let db = dunder::db::Db::open(&config.database_path).await?;
        let moved = db
            .transition_request_state(
                pur1_id,
                RequestState::Registered,
                RequestState::Settling,
                TransitionDetails {
                    now: dunder::time::unix_now_secs(),
                    ..Default::default()
                },
            )
            .await?;
        assert!(moved, "pur1 must move registered -> settling");
        db.close().await;
    }

    let app =
        App::start_with_timings(config.clone(), channel_timings, fast_payment_timings()).await?;
    let base_url = format!("http://{}", app.listen_addr());

    let pay1_status = tokio::time::timeout(Duration::from_secs(20), pay1_handle).await???;
    assert_eq!(pay1_status, Some(PaymentStatus::Succeeded as i32));

    // Wait for pur1 to reach `settled` with all HTLC parts final.
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let state = app
                .db()
                .get_channel_request(pur1_id)
                .await?
                .ok_or("pur1 missing")?
                .state;
            let htlcs = app.db().list_request_htlcs(pur1_id).await?;
            if state == RequestState::Settled
                && !htlcs.is_empty()
                && htlcs
                    .iter()
                    .all(|h| h.resolution == HtlcResolution::Settled)
            {
                return Ok::<_, Box<dyn std::error::Error + Send + Sync>>(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await??;

    let attempts_before_pause = app.db().list_request_open_attempt_ids(pur1_id).await?;
    assert!(
        attempts_before_pause.is_empty(),
        "no open attempt may be reserved while wallet is offline"
    );

    // 2. Admin logs in and pauses channel opening; verify overview updates immediately
    // (not hidden by the 5s overview cache) and pause persists across a restart.
    let cookie = admin_login(http, &base_url, origin, admin_priv, admin_pubkey).await?;

    let overview_before: Value = http
        .get(format!("{base_url}/admin/api/overview"))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-origin")
        .header("cookie", &cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(overview_before["channelOpeningEnabled"], true);
    assert_eq!(overview_before["channelOpeningConfigEnabled"], true);
    assert_eq!(overview_before["channelOpeningPaused"], false);
    assert_eq!(overview_before["owed"]["count"], 1);

    // Bad cases: missing or mismatched Dunder-Acting-Admin header on a write is refused
    // (400 / 409) without toggling channel opening or recording an action row.
    let missing_hdr_resp = http
        .post(format!("{base_url}/admin/api/channel-opening"))
        .header("x-forwarded-proto", "https")
        .header("origin", origin)
        .header("cookie", &cookie)
        .json(&json!({ "paused": true, "note": "missing acting admin" }))
        .send()
        .await?;
    assert_eq!(missing_hdr_resp.status(), 400);
    let missing_hdr_json: Value = missing_hdr_resp.json().await?;
    assert_eq!(missing_hdr_json["code"], "ACTING_ADMIN_REQUIRED");

    let other_admin_pk = format!("03{}", "9".repeat(64));
    let mismatch_hdr_resp = http
        .post(format!("{base_url}/admin/api/channel-opening"))
        .header("x-forwarded-proto", "https")
        .header("origin", origin)
        .header("cookie", &cookie)
        .header("dunder-acting-admin", &other_admin_pk)
        .json(&json!({ "paused": true, "note": "wrong acting admin" }))
        .send()
        .await?;
    assert_eq!(mismatch_hdr_resp.status(), 409);
    let mismatch_hdr_json: Value = mismatch_hdr_resp.json().await?;
    assert_eq!(mismatch_hdr_json["code"], "ACTING_ADMIN_MISMATCH");

    let pause_resp = http
        .post(format!("{base_url}/admin/api/channel-opening"))
        .header("x-forwarded-proto", "https")
        .header("origin", origin)
        .header("cookie", &cookie)
        .header("dunder-acting-admin", admin_pubkey)
        .json(&json!({ "paused": true, "note": "maintenance pause" }))
        .send()
        .await?;
    assert_eq!(pause_resp.status(), 200);
    let pause_json: Value = pause_resp.json().await?;
    assert_eq!(pause_json["status"], "OK");
    assert_eq!(pause_json["channelOpeningEnabled"], false);
    assert_eq!(pause_json["channelOpeningConfigEnabled"], true);
    assert_eq!(pause_json["channelOpeningPaused"], true);
    assert_eq!(pause_json["changed"], true);
    assert_eq!(pause_json["action"]["action"], "pause_channel_opening");

    // Pausing again when already paused is a no-op and writes no action row.
    let pause_again: Value = http
        .post(format!("{base_url}/admin/api/channel-opening"))
        .header("x-forwarded-proto", "https")
        .header("origin", origin)
        .header("cookie", &cookie)
        .header("dunder-acting-admin", admin_pubkey)
        .json(&json!({ "paused": true, "note": "already paused" }))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(pause_again["status"], "OK");
    assert_eq!(pause_again["changed"], false);
    assert!(pause_again["action"].is_null());

    // Overview reflects the pause immediately (inside the 5s cache window).
    let overview_paused: Value = http
        .get(format!("{base_url}/admin/api/overview"))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-origin")
        .header("cookie", &cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(overview_paused["channelOpeningEnabled"], false);
    assert_eq!(overview_paused["channelOpeningConfigEnabled"], true);
    assert_eq!(overview_paused["channelOpeningPaused"], true);

    // Restart Dunder to verify the runtime pause flag survives restart (and the admin
    // session cookie stored in SQLite still works).
    app.shutdown().await?;
    let app =
        App::start_with_timings(config.clone(), channel_timings, fast_payment_timings()).await?;
    let base_url = format!("http://{}", app.listen_addr());

    let overview_after_restart: Value = http
        .get(format!("{base_url}/admin/api/overview"))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-origin")
        .header("cookie", &cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(overview_after_restart["channelOpeningEnabled"], false);
    assert_eq!(overview_after_restart["channelOpeningConfigEnabled"], true);
    assert_eq!(overview_after_restart["channelOpeningPaused"], true);

    // 3. Wallet connects while paused -> no attempt is reserved; `/claim` reports `paused`;
    // a new registration is refused; `service-status` reports unavailable.
    cluster.connect_peer("wallet", "dunder").await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let peers = dunder_lnd
                .lightning()
                .list_peers(ListPeersRequest { latest_error: true })
                .await?
                .into_inner()
                .peers;
            if peers.iter().any(|p| p.pub_key == wallet_pubkey) {
                return Ok::<_, lnd_grpc_rust::LndClientError>(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;

    let claim_paused_body =
        sign_wallet_request(wallet_lnd, wallet_pubkey, "/api/v1/claim", json!({})).await?;
    let claim_paused: Value = http
        .post(format!("{base_url}/api/v1/claim"))
        .json(&claim_paused_body)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(claim_paused["status"], "OK");
    assert_eq!(claim_paused["owed"]["requestId"], pur1_id);
    assert_eq!(claim_paused["owed"]["status"], "paused");

    let status_paused: Value = http
        .get(format!("{base_url}/api/v1/service-status"))
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(status_paused["receive"]["available"], false);
    assert_eq!(status_paused["purchase"]["available"], false);

    let reg_while_paused_body = sign_wallet_request(
        wallet_lnd,
        wallet_pubkey,
        "/api/v1/register",
        json!({ "amountSat": 100_000 }),
    )
    .await?;
    let reg_while_paused = http
        .post(format!("{base_url}/api/v1/register"))
        .json(&reg_while_paused_body)
        .send()
        .await?;
    assert_eq!(reg_while_paused.status(), 503);
    let reg_while_paused_json: Value = reg_while_paused.json().await?;
    assert_eq!(reg_while_paused_json["code"], "PRODUCT_DISABLED");

    // Watch for a fixed time (many channel-worker passes) while the wallet is online. What a
    // wrong open needs before it shows does not shrink with the poll interval.
    tokio::time::sleep(Duration::from_millis(1_200)).await;
    assert!(
        app.db()
            .list_request_open_attempt_ids(pur1_id)
            .await?
            .is_empty(),
        "no open attempt may be reserved while paused"
    );
    assert_eq!(
        app.db()
            .get_channel_request(pur1_id)
            .await?
            .ok_or("pur1 missing")?
            .state,
        RequestState::Settled
    );

    // 4. Bad case: refund without a session is refused (401) and writes nothing.
    let unauth_refund = http
        .post(format!("{base_url}/admin/api/requests/{pur1_id}/refund"))
        .header("x-forwarded-proto", "https")
        .header("origin", origin)
        .json(&json!({ "note": "unauthorized refund attempt", "amountMsat": 0 }))
        .send()
        .await?;
    assert_eq!(unauth_refund.status(), 401);
    assert_eq!(
        app.db()
            .get_channel_request(pur1_id)
            .await?
            .ok_or("pur1 missing")?
            .state,
        RequestState::Settled
    );

    // Record Dunder's balance and channel count before refund + resume.
    let onchain_before_refund = dunder_onchain_total_sat(dunder_lnd).await?;
    let (wallet_open_before, wallet_pending_before) =
        peer_open_and_pending_channel_counts(dunder_lnd, wallet_pubkey).await?;
    assert_eq!(wallet_pending_before, 0);

    // Read settled amount received from request detail before refunding.
    let pur1_before_refund: Value = http
        .get(format!("{base_url}/admin/api/requests/{pur1_id}"))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-origin")
        .header("cookie", &cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(pur1_before_refund["status"], "OK");
    let pur1_received_msat = pur1_before_refund["receivedMsat"]
        .as_i64()
        .ok_or("missing pur1 receivedMsat")?;
    assert!(pur1_received_msat > 0);
    assert_eq!(
        pur1_received_msat,
        pur1_before_refund["request"]["invoiceAmountMsat"]
            .as_i64()
            .ok_or("missing pur1 invoiceAmountMsat")?
    );

    // Bad case: refunding 1 msat more than what arrived is refused (409) and writes nothing.
    let over_refund = http
        .post(format!("{base_url}/admin/api/requests/{pur1_id}/refund"))
        .header("x-forwarded-proto", "https")
        .header("origin", origin)
        .header("cookie", &cookie)
        .header("dunder-acting-admin", admin_pubkey)
        .json(&json!({
            "note": "one msat too much",
            "amountMsat": pur1_received_msat + 1
        }))
        .send()
        .await?;
    assert_eq!(over_refund.status(), 409);
    let over_refund_json: Value = over_refund.json().await?;
    assert_eq!(over_refund_json["code"], "REFUND_AMOUNT_EXCEEDS_RECEIVED");
    assert!(
        over_refund_json["reason"]
            .as_str()
            .is_some_and(|r| r.contains(&pur1_received_msat.to_string())),
        "refusal reason must state received amount: {over_refund_json}"
    );
    assert_eq!(
        app.db()
            .get_channel_request(pur1_id)
            .await?
            .ok_or("pur1 missing")?
            .state,
        RequestState::Settled
    );

    // 5. Admin records a refund for pur1 while paused.
    let refund_resp = http
        .post(format!("{base_url}/admin/api/requests/{pur1_id}/refund"))
        .header("x-forwarded-proto", "https")
        .header("origin", origin)
        .header("cookie", &cookie)
        .header("dunder-acting-admin", admin_pubkey)
        .json(&json!({
            "note": "refunded purchase fee by hand ref=e2e-1",
            "amountMsat": pur1_received_msat
        }))
        .send()
        .await?;
    assert_eq!(refund_resp.status(), 200);
    let refund_json: Value = refund_resp.json().await?;
    assert_eq!(refund_json["status"], "OK");
    assert_eq!(refund_json["request"]["id"], pur1_id);
    assert_eq!(refund_json["request"]["state"], "refunded");
    assert_eq!(refund_json["receivedMsat"], pur1_received_msat);
    assert!(refund_json["request"].get("preimage").is_none());
    assert_eq!(refund_json["action"]["action"], "refund_request");
    assert_eq!(refund_json["action"]["requestId"], pur1_id);
    assert_eq!(refund_json["action"]["amountMsat"], pur1_received_msat);

    // Bad case: second refund of the same request is refused (409) and writes no action.
    let second_refund = http
        .post(format!("{base_url}/admin/api/requests/{pur1_id}/refund"))
        .header("x-forwarded-proto", "https")
        .header("origin", origin)
        .header("cookie", &cookie)
        .header("dunder-acting-admin", admin_pubkey)
        .json(&json!({ "note": "duplicate refund", "amountMsat": pur1_received_msat }))
        .send()
        .await?;
    assert_eq!(second_refund.status(), 409);
    let second_refund_json: Value = second_refund.json().await?;
    assert_eq!(second_refund_json["code"], "REQUEST_NOT_REFUNDABLE");

    // Request detail includes receivedMsat and the recorded refund action with amountMsat.
    let pur1_detail: Value = http
        .get(format!("{base_url}/admin/api/requests/{pur1_id}"))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-origin")
        .header("cookie", &cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(pur1_detail["request"]["state"], "refunded");
    assert_eq!(pur1_detail["receivedMsat"], pur1_received_msat);
    let pur1_actions = pur1_detail["actions"]
        .as_array()
        .ok_or("missing pur1 actions")?;
    assert_eq!(pur1_actions.len(), 1);
    assert_eq!(pur1_actions[0]["action"], "refund_request");
    assert_eq!(pur1_actions[0]["amountMsat"], pur1_received_msat);

    // 6. Admin resumes channel opening; wait well past multiple worker passes to prove NO
    // channel is ever opened for the refunded pur1 and Dunder's balance does not drop.
    let resume_resp = http
        .post(format!("{base_url}/admin/api/channel-opening"))
        .header("x-forwarded-proto", "https")
        .header("origin", origin)
        .header("cookie", &cookie)
        .header("dunder-acting-admin", admin_pubkey)
        .json(&json!({ "paused": false, "note": "resuming after refund" }))
        .send()
        .await?;
    assert_eq!(resume_resp.status(), 200);
    let resume_json: Value = resume_resp.json().await?;
    assert_eq!(resume_json["status"], "OK");
    assert_eq!(resume_json["channelOpeningEnabled"], true);
    assert_eq!(resume_json["channelOpeningConfigEnabled"], true);
    assert_eq!(resume_json["channelOpeningPaused"], false);
    assert_eq!(resume_json["changed"], true);
    assert_eq!(resume_json["action"]["action"], "resume_channel_opening");

    // Overview immediately reflects the resumed state and updated refunded/owed counts.
    let overview_resumed: Value = http
        .get(format!("{base_url}/admin/api/overview"))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-origin")
        .header("cookie", &cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(overview_resumed["channelOpeningEnabled"], true);
    assert_eq!(overview_resumed["channelOpeningPaused"], false);
    assert_eq!(overview_resumed["requestsByState"]["refunded"], 1);
    assert_eq!(overview_resumed["owed"]["count"], 0);

    // Wait 2.0 s (many channel-worker passes) and call `/claim`.
    tokio::time::sleep(Duration::from_millis(2_000)).await;
    let claim_after_refund_body =
        sign_wallet_request(wallet_lnd, wallet_pubkey, "/api/v1/claim", json!({})).await?;
    let claim_after_refund: Value = http
        .post(format!("{base_url}/api/v1/claim"))
        .json(&claim_after_refund_body)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(claim_after_refund["status"], "OK");
    assert!(claim_after_refund["owed"].is_null());

    assert_eq!(
        app.db()
            .get_channel_request(pur1_id)
            .await?
            .ok_or("pur1 missing")?
            .state,
        RequestState::Refunded
    );
    assert!(
        app.db()
            .list_request_open_attempt_ids(pur1_id)
            .await?
            .is_empty(),
        "refunded request must never get an open attempt after resume"
    );
    let (wallet_open_after_wait, wallet_pending_after_wait) =
        peer_open_and_pending_channel_counts(dunder_lnd, wallet_pubkey).await?;
    assert_eq!(
        wallet_open_after_wait, wallet_open_before,
        "no new channel may open on lnd for the refunded request"
    );
    assert_eq!(wallet_pending_after_wait, 0);
    let onchain_after_wait = dunder_onchain_total_sat(dunder_lnd).await?;
    assert_eq!(
        onchain_after_wait, onchain_before_refund,
        "Dunder's on-chain balance must not drop for a refunded request"
    );

    // 7. After resume, a second request opens a channel cleanly.
    let pur2_body = sign_wallet_request(
        wallet_lnd,
        wallet_pubkey,
        "/api/v1/purchase",
        json!({ "capacitySat": 100_000 }),
    )
    .await?;
    let pur2_resp = http
        .post(format!("{base_url}/api/v1/purchase"))
        .json(&pur2_body)
        .send()
        .await?;
    assert_eq!(pur2_resp.status(), 200);
    let pur2_json: Value = pur2_resp.json().await?;
    let pur2_payreq = pur2_json["paymentRequest"]
        .as_str()
        .ok_or("missing pur2 paymentRequest")?
        .to_string();
    let pur2_hash = pur2_json["paymentHash"]
        .as_str()
        .ok_or("missing pur2 paymentHash")?
        .to_string();

    let pay2_status = tokio::time::timeout(
        Duration::from_secs(20),
        send_payment_to_completion(payer_lnd.clone(), pur2_payreq),
    )
    .await??;
    assert_eq!(pay2_status, Some(PaymentStatus::Succeeded as i32));

    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let h = pur2_hash.clone();
            let state: String = app
                .db()
                .call(move |conn| {
                    Ok(conn.query_row(
                        "SELECT state FROM channel_request WHERE payment_hash = ?1",
                        [h],
                        |row| row.get(0),
                    )?)
                })
                .await?;
            if state == "opened" {
                return Ok::<_, dunder::db::DbError>(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await??;

    // Verify lnd now shows exactly one additional channel with wallet (for pur2, not pur1).
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let (open, _) = peer_open_and_pending_channel_counts(dunder_lnd, wallet_pubkey).await?;
            if open == wallet_open_before + 1 {
                return Ok::<_, lnd_grpc_rust::LndClientError>(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await??;

    // 8. Bad case (lnd baseline check before refund): a settled purchase with a
    // sent-then-cancelled attempt whose baselines do not contain the wallet's existing
    // channel must be refused with UNEXPLAINED_WALLET_CHANNEL and record nothing.
    let ghost_id: i64 = {
        let pk = wallet_pubkey.to_string();
        let now = dunder::time::unix_now_secs();
        app.db()
            .call(move |conn| {
                let preimage = dunder::preimage::Preimage::from_bytes([0x42u8; 32]);
                let payment_hash = preimage.payment_hash_hex();
                let fee_msat: i64 = 5_000_000;
                let inserted = dunder::db::insert_channel_request_with_cap(
                    conn,
                    &dunder::db::NewChannelRequest {
                        kind: RequestKind::Purchase,
                        pubkey: pk.clone(),
                        payment_hash,
                        preimage,
                        invoice: Some("lnbc1ghost".to_string()),
                        lnd_add_index: Some(999_999),
                        invoice_amount_msat: fee_msat,
                        fee_msat,
                        capacity_sat: 100_000,
                        push_sat: 0,
                        created_at: now,
                        expires_at: now + 600,
                    },
                    &|| now,
                    600,
                    100,
                    0,
                )?;
                let req_id = match inserted {
                    dunder::db::InsertRequestOutcome::Inserted { id, .. } => id,
                    other => {
                        return Err(dunder::db::DbError::CorruptData(format!(
                            "unexpected ghost insert outcome: {other:?}"
                        )));
                    }
                };
                assert!(dunder::db::transition_request_state(
                    conn,
                    req_id,
                    RequestState::Registered,
                    RequestState::Settling,
                    &TransitionDetails {
                        now,
                        ..Default::default()
                    },
                )?);
                assert!(dunder::db::settle_request_with_htlcs(
                    conn,
                    req_id,
                    &[dunder::db::NewRequestHtlc {
                        chan_id: 9_999_999,
                        htlc_index: 1,
                        amount_msat: fee_msat,
                        expiry_height: 850_000,
                    }],
                    now,
                )?);
                dunder::db::apply_htlc_resolutions(
                    conn,
                    req_id,
                    &[dunder::db::HtlcResolutionUpdate {
                        chan_id: 9_999_999,
                        htlc_index: 1,
                        resolution: HtlcResolution::Settled,
                        offchain: true,
                    }],
                    now,
                )?;
                let attempt_id = "deadbeefdeadbeefdeadbeefdeadbeef";
                dunder::db::reserve_channel_open_attempt(
                    conn,
                    &dunder::db::NewChannelOpenAttempt {
                        id: attempt_id.to_string(),
                        request_id: req_id,
                        pubkey: pk,
                        capacity_sat: 100_000,
                        push_sat: 0,
                        zero_conf: true,
                        taproot: true,
                        baseline_open_channel_points: "[]".to_string(),
                        baseline_closed_channel_points: "[]".to_string(),
                        created_at: now,
                    },
                )?;
                assert!(dunder::db::mark_open_attempt_sent(conn, attempt_id, now)?);
                assert!(dunder::db::mark_open_attempt_unknown(
                    conn,
                    attempt_id,
                    FailureKind::Rejected,
                    Some("synthetic"),
                    now,
                )?);
                assert!(dunder::db::cancel_open_attempt(
                    conn,
                    attempt_id,
                    OpenAttemptState::Unknown,
                    None,
                    now,
                )?);
                Ok(req_id)
            })
            .await?
    };

    let ghost_refund = http
        .post(format!("{base_url}/admin/api/requests/{ghost_id}/refund"))
        .header("x-forwarded-proto", "https")
        .header("origin", origin)
        .header("cookie", &cookie)
        .header("dunder-acting-admin", admin_pubkey)
        .json(&json!({
            "note": "should be refused by lnd baseline check",
            "amountMsat": 5_000_000
        }))
        .send()
        .await?;
    assert_eq!(ghost_refund.status(), 409);
    let ghost_refund_json: Value = ghost_refund.json().await?;
    assert_eq!(ghost_refund_json["code"], "UNEXPLAINED_WALLET_CHANNEL");
    assert!(
        ghost_refund_json["reason"]
            .as_str()
            .is_some_and(|r| r.contains(':')),
        "UNEXPLAINED_WALLET_CHANNEL reason must name the unexplained channel point: {ghost_refund_json}"
    );
    assert_eq!(
        app.db()
            .get_channel_request(ghost_id)
            .await?
            .ok_or("ghost request missing")?
            .state,
        RequestState::Settled
    );

    // Verify GET /admin/api/actions returns exactly the 3 real actions newest first,
    // with amountMsat present on the refund action and null on the switch actions.
    let actions_json: Value = http
        .get(format!("{base_url}/admin/api/actions?limit=10"))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-origin")
        .header("cookie", &cookie)
        .send()
        .await?
        .json()
        .await?;
    assert_eq!(actions_json["status"], "OK");
    let actions = actions_json["actions"]
        .as_array()
        .ok_or("missing actions array")?;
    assert_eq!(actions.len(), 3);
    assert_eq!(actions[0]["action"], "resume_channel_opening");
    assert!(actions[0]["amountMsat"].is_null());
    assert_eq!(actions[1]["action"], "refund_request");
    assert_eq!(actions[1]["requestId"], pur1_id);
    assert_eq!(actions[1]["amountMsat"], pur1_received_msat);
    assert_eq!(actions[2]["action"], "pause_channel_opening");
    assert!(actions[2]["amountMsat"].is_null());
    assert!(actions_json["nextBeforeId"].is_null());

    Ok(app)
}
