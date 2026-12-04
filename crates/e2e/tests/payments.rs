use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dunder::channels::ChannelTimings;
use dunder::db::HtlcResolution;
use dunder::lnd::{InvoiceLookup, Lnd, LndHtlcState, LndInvoiceState};
use dunder::payments::{DEFAULT_FAST_POLL_INTERVAL, PaymentWorkerTimings};
use dunder::{App, AppHandle};
use dunder_e2e::{
    AcceptAction, AutoChannelAcceptor, ManualChannelAcceptor, TempDir, dunder_lnd_node,
    sign_wallet_request, wallet_lnd_node, with_cluster, write_dunder_config,
};
use lnd_grpc_rust::LndClient;
use lnd_grpc_rust::lnrpc::invoice::InvoiceState;
use lnd_grpc_rust::lnrpc::payment::PaymentStatus;
use lnd_grpc_rust::lnrpc::{
    DisconnectPeerRequest, ListChannelsRequest, ListPeersRequest, PaymentHash,
};
use lnd_grpc_rust::routerrpc::SendPaymentRequest;
use reqwest::Client;
use serde_json::{Value, json};
use spawn_lnd::NodeConfig;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// Transparent loopback TCP forwarder placed in front of Dunder's lnd gRPC port so the
/// test can forcibly sever all active HTTP/2 connections (and thus all live
/// `SubscribeSingleInvoice` streams) while keeping TLS verified end-to-end.
struct TcpProxy {
    listen_addr: String,
    connections: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accept_task: JoinHandle<()>,
}

impl TcpProxy {
    async fn start(upstream: String) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let listen_addr = listener.local_addr()?.to_string();
        let connections: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let conns_for_accept = Arc::clone(&connections);

        let accept_task = tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = listener.accept().await else {
                    break;
                };
                let upstream = upstream.clone();
                let handle = tokio::spawn(async move {
                    let Ok(mut server) = TcpStream::connect(&upstream).await else {
                        return;
                    };
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                });
                let mut guard = conns_for_accept
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.retain(|h| !h.is_finished());
                guard.push(handle);
            }
        });

        Ok(Self {
            listen_addr,
            connections,
            accept_task,
        })
    }

    fn addr(&self) -> &str {
        &self.listen_addr
    }

    /// Aborts every forwarded TCP connection and waits for all tasks to exit so the
    /// sockets are closed before returning. Returns how many live connections were dropped.
    async fn drop_connections(&self) -> usize {
        let handles: Vec<JoinHandle<()>> = {
            let mut guard = self
                .connections
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        let mut dropped = 0;
        for handle in &handles {
            if !handle.is_finished() {
                dropped += 1;
            }
            handle.abort();
        }
        for handle in handles {
            let _ = handle.await;
        }
        dropped
    }

    async fn stop(mut self) {
        self.accept_task.abort();
        let _ = (&mut self.accept_task).await;
        let _ = self.drop_connections().await;
    }
}

/// Fast timer used after the restart in scenario 4: long enough that two passes the timer
/// started cannot be mistaken for two passes an invoice stream woke.
const SLOWED_FAST_POLL_INTERVAL: Duration = Duration::from_secs(4);

fn stream_driven_payment_timings() -> PaymentWorkerTimings {
    PaymentWorkerTimings {
        fast_poll_interval: DEFAULT_FAST_POLL_INTERVAL,
        // Set very long so that no scenario can pass by leaning on the slow timer. (Dunder
        // caps it at half of `invoice.maxHoldSecs`, which is still longer than any wait in
        // this test.)
        slow_poll_interval: Duration::from_secs(3600),
    }
}

async fn channel_local_balance_with_peer_sat(
    client: &mut LndClient,
    peer_pubkey: &str,
) -> Result<i64, lnd_grpc_rust::LndClientError> {
    let resp = client
        .lightning()
        .list_channels(ListChannelsRequest {
            active_only: false,
            ..Default::default()
        })
        .await?
        .into_inner();
    let total = resp
        .channels
        .into_iter()
        .filter(|ch| ch.remote_pubkey == peer_pubkey)
        .map(|ch| ch.local_balance)
        .sum();
    Ok(total)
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

async fn wait_for_final_htlcs(
    app: &AppHandle,
    payment_hash: &str,
    expected_amount_msat: i64,
    require_opened: bool,
) -> Result<
    (String, Option<String>, Vec<(u64, u64, i64, HtlcResolution)>),
    Box<dyn std::error::Error + Send + Sync>,
> {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let hash = payment_hash.to_string();
            let snapshot = app
                .db()
                .call(move |conn| {
                    let (id, state, amount_paid_msat, channel_point): (
                        i64,
                        String,
                        Option<i64>,
                        Option<String>,
                    ) = conn.query_row(
                        "SELECT id, state, amount_paid_msat, channel_point FROM channel_request WHERE payment_hash = ?1",
                        [hash],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )?;
                    let htlcs = dunder::db::list_request_htlcs(conn, id)?;
                    Ok((state, amount_paid_msat, channel_point, htlcs))
                })
                .await?;

            let (state, amount_paid_msat, channel_point, htlcs) = snapshot;
            let state_ok = if require_opened {
                state == "opened"
            } else {
                state == "settled" || state == "opened"
            };
            if state_ok
                && amount_paid_msat == Some(expected_amount_msat)
                && !htlcs.is_empty()
                && htlcs
                    .iter()
                    .all(|h| h.resolution == HtlcResolution::Settled)
            {
                return Ok((
                    state,
                    channel_point,
                    htlcs
                        .into_iter()
                        .map(|h| (h.chan_id, h.htlc_index, h.amount_msat, h.resolution))
                        .collect(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await?
}

async fn wait_for_cancelled(
    app: &AppHandle,
    payment_hash: &str,
) -> Result<(Option<i64>, i64), Box<dyn std::error::Error + Send + Sync>> {
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let hash = payment_hash.to_string();
            let (state, amount_paid_msat, htlc_count): (String, Option<i64>, i64) = app
                .db()
                .call(move |conn| {
                    let (id, state, paid): (i64, String, Option<i64>) = conn.query_row(
                        "SELECT id, state, amount_paid_msat FROM channel_request WHERE payment_hash = ?1",
                        [hash],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )?;
                    let count: i64 = conn.query_row(
                        "SELECT COUNT(*) FROM request_htlc WHERE request_id = ?1",
                        [id],
                        |row| row.get(0),
                    )?;
                    Ok((state, paid, count))
                })
                .await?;

            if state == "cancelled" {
                return Ok((amount_paid_msat, htlc_count));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await?
}

/// Runs the M3/M4.1 payment-handling end-to-end scenarios on one 4-node regtest cluster
/// with the payment worker's slow fallback timer set to one hour so streams and wakes must
/// drive handling:
/// - `dunder`: Dunder's lnd node (`--store-final-htlc-resolutions`), funded on-chain.
/// - `wallet1`, `wallet2`: Blixt-like wallets connected as peers without channels.
/// - `payer`: Lightning payer node with a confirmed channel to `dunder`.
///
/// Scenarios:
/// 1. Paid and settled (with finality verified via `LookupHtlcResolution`).
/// 2. A wallet with a `settled` request pays a second invoice it registered earlier: the held
///    payment is cancelled and the payer refunded. A new registration is refused (409).
/// 3. Wallet offline -> held invoice cancelled, payer refunded, no `request_htlc` rows.
/// 4. Dunder shuts down and restarts while a payment is held -> advances to `settled` and final.
/// 5. Active gRPC stream is dropped while an invoice is unpaid -> stream reconnects and a
///    subsequent payment is still settled and opened without waiting for the 1-hour slow timer.
#[tokio::test]
async fn payment_lifecycle_settle_refuse_cancel_and_restart_recovery() {
    let nodes = [
        dunder_lnd_node("dunder"),
        wallet_lnd_node("wallet1"),
        wallet_lnd_node("wallet2"),
        NodeConfig::new("payer"),
    ];

    with_cluster(nodes, |cluster| async move {
        let temp_dir = TempDir::new("payments").expect("create temp dir");

        cluster
            .fund_nodes_with_amount(["dunder", "dunder", "dunder", "payer"], 0.1)
            .await
            .expect("fund dunder (3 UTXOs) and payer");
        cluster
            .open_channel_with_amount("payer", "dunder", 500_000)
            .await
            .expect("open confirmed payer -> dunder channel");
        cluster
            .connect_peer("wallet1", "dunder")
            .await
            .expect("connect wallet1 peer");
        cluster
            .connect_peer("wallet2", "dunder")
            .await
            .expect("connect wallet2 peer");

        let wallet1_pubkey = cluster
            .node("wallet1")
            .expect("wallet1 node")
            .lnd()
            .public_key
            .clone();
        let wallet2_pubkey = cluster
            .node("wallet2")
            .expect("wallet2 node")
            .lnd()
            .public_key
            .clone();
        let payer_pubkey = cluster
            .node("payer")
            .expect("payer node")
            .lnd()
            .public_key
            .clone();

        let (mut config, _config_path) =
            write_dunder_config(&cluster, "dunder", temp_dir.path()).expect("write dunder config");
        let lnd_proxy = TcpProxy::start(config.lnd.grpc_address.clone())
            .await
            .expect("start lnd TCP proxy");
        config.lnd.grpc_address = lnd_proxy.addr().to_string();

        let payment_timings = stream_driven_payment_timings();
        let app = App::start_with_timings(
            config.clone(),
            ChannelTimings::default(),
            payment_timings,
        )
        .await
        .expect("start dunder");
        let base_url = format!("http://{}", app.listen_addr());

        let clients = cluster.connect_nodes().await.expect("connect lnd clients");
        let mut dunder_lnd = clients.get_cloned("dunder").expect("dunder client");
        let mut wallet1_lnd = clients.get_cloned("wallet1").expect("wallet1 client");
        let mut wallet2_lnd = clients.get_cloned("wallet2").expect("wallet2 client");
        let payer_lnd = clients.get_cloned("payer").expect("payer client");

        // Hold wallet1's channel open during scenario 2 so reg1 stays in `settled` while
        // scenario 2 verifies INCOMPLETE_PAID_REQUEST; then release it to complete opening.
        let mut wallet1_acceptor = ManualChannelAcceptor::start(wallet1_lnd.clone())
            .await
            .expect("start wallet1 manual channel acceptor");
        let wallet2_acceptor =
            AutoChannelAcceptor::start(wallet2_lnd.clone(), AcceptAction::Accept)
                .await
                .expect("start wallet2 auto channel acceptor");

        let http = Client::builder()
            .timeout(Duration::from_secs(20))
            .build()
            .expect("build reqwest client");

        let initial_balance_sat =
            channel_local_balance_with_peer_sat(&mut dunder_lnd, &payer_pubkey)
                .await
                .expect("read initial dunder balance");

        // --- Scenario 1: Paid and settled ---
        let amount1_sat = 100_000u64;
        let amount1_msat = (amount1_sat * 1000) as i64;
        let reg1_body = sign_wallet_request(
            &mut wallet1_lnd,
            &wallet1_pubkey,
            "/api/v1/register",
            json!({ "amountSat": amount1_sat, "description": "scenario 1" }),
        )
        .await
        .expect("sign wallet1 register");
        let reg1_resp = http
            .post(format!("{base_url}/api/v1/register"))
            .json(&reg1_body)
            .send()
            .await
            .expect("POST /api/v1/register wallet1");
        assert_eq!(reg1_resp.status(), 200);
        let reg1_json: Value = reg1_resp.json().await.expect("parse reg1 JSON");
        let reg1_payreq = reg1_json["paymentRequest"]
            .as_str()
            .expect("paymentRequest")
            .to_string();
        let reg1_hash = reg1_json["paymentHash"]
            .as_str()
            .expect("paymentHash")
            .to_string();

        // A second invoice for the same wallet, registered while neither is paid. Paying
        // both is the attempt in scenario 2.
        let extra_body = sign_wallet_request(
            &mut wallet1_lnd,
            &wallet1_pubkey,
            "/api/v1/register",
            json!({ "amountSat": 60_000, "description": "scenario 2 second invoice" }),
        )
        .await
        .expect("sign wallet1 extra register");
        let extra_resp = http
            .post(format!("{base_url}/api/v1/register"))
            .json(&extra_body)
            .send()
            .await
            .expect("POST extra register for wallet1");
        assert_eq!(extra_resp.status(), 200);
        let extra_json: Value = extra_resp.json().await.expect("parse extra JSON");
        let extra_payreq = extra_json["paymentRequest"]
            .as_str()
            .expect("paymentRequest")
            .to_string();
        let extra_hash = extra_json["paymentHash"]
            .as_str()
            .expect("paymentHash")
            .to_string();

        let pay1_started = Instant::now();
        let pay1_status = tokio::time::timeout(
            Duration::from_secs(20),
            send_payment_to_completion(payer_lnd.clone(), reg1_payreq),
        )
        .await
        .expect("scenario 1 payment timed out")
        .expect("scenario 1 SendPaymentV2");
        assert_eq!(pay1_status, Some(PaymentStatus::Succeeded as i32));
        let pay1_settled_elapsed = pay1_started.elapsed();

        let (state1, _, htlcs1) = wait_for_final_htlcs(&app, &reg1_hash, amount1_msat, false)
            .await
            .expect("scenario 1 settled and final");
        let pay1_final_elapsed = pay1_started.elapsed();
        eprintln!(
            "scenario 1: payment succeeded in {:?}, settled+final in {:?}, state={state1}, parts={:?}",
            pay1_settled_elapsed, pay1_final_elapsed, htlcs1
        );
        assert_eq!(state1, "settled");
        let htlc1_sum: i64 = htlcs1.iter().map(|(_, _, amt, _)| *amt).sum();
        assert_eq!(htlc1_sum, amount1_msat);

        // Wait until Dunder's channel opener has started opening wallet1's channel (held by acceptor).
        let held_open_req = tokio::time::timeout(Duration::from_secs(10), wallet1_acceptor.next_request())
            .await
            .expect("timed out waiting for wallet1 channel open request")
            .expect("wallet1 channel open request");

        let balance_after_1 = channel_local_balance_with_peer_sat(&mut dunder_lnd, &payer_pubkey)
            .await
            .expect("read balance after scenario 1");
        assert_eq!(
            balance_after_1,
            initial_balance_sat + amount1_sat as i64,
            "dunder channel balance must rise by the exact settled invoice amount"
        );

        let status1_body = sign_wallet_request(
            &mut wallet1_lnd,
            &wallet1_pubkey,
            "/api/v1/check-status",
            json!({}),
        )
        .await
        .expect("sign wallet1 check-status");
        let status1_resp = http
            .post(format!("{base_url}/api/v1/check-status"))
            .json(&status1_body)
            .send()
            .await
            .expect("POST /api/v1/check-status wallet1");
        assert_eq!(status1_resp.status(), 200);
        let status1_json: Value = status1_resp.json().await.expect("parse status1");
        let reqs1 = status1_json["requests"].as_array().expect("requests array");
        assert_eq!(reqs1.len(), 2);
        let paid1 = reqs1
            .iter()
            .find(|r| r["paymentHash"] == reg1_hash)
            .expect("scenario 1 request listed");
        assert_eq!(paid1["state"], "settled");
        assert_eq!(paid1["invoiceAmountMsat"], amount1_msat);

        // --- Scenario 2: a wallet with a paid request cannot get a second one ---
        // Paying the invoice registered before the first payment: Dunder holds the payment,
        // sees the wallet's paid request, and cancels, so the payer is refunded.
        let extra_status = tokio::time::timeout(
            Duration::from_secs(20),
            send_payment_to_completion(payer_lnd.clone(), extra_payreq),
        )
        .await
        .expect("scenario 2 payment timed out")
        .expect("scenario 2 SendPaymentV2");
        assert_eq!(extra_status, Some(PaymentStatus::Failed as i32));
        let (extra_paid, extra_htlc_count) = wait_for_cancelled(&app, &extra_hash)
            .await
            .expect("scenario 2 second invoice cancelled");
        assert_eq!(extra_paid, None);
        assert_eq!(extra_htlc_count, 0);

        // Registering a new request is refused outright (409).
        let second_body = sign_wallet_request(
            &mut wallet1_lnd,
            &wallet1_pubkey,
            "/api/v1/register",
            json!({ "amountSat": 50_000 }),
        )
        .await
        .expect("sign wallet1 second register");
        let second_resp = http
            .post(format!("{base_url}/api/v1/register"))
            .json(&second_body)
            .send()
            .await
            .expect("POST second register for wallet1");
        assert_eq!(second_resp.status(), 409);
        let second_json: Value = second_resp.json().await.expect("parse 409 JSON");
        assert_eq!(second_json["code"], "INCOMPLETE_PAID_REQUEST");

        let balance_after_2 = channel_local_balance_with_peer_sat(&mut dunder_lnd, &payer_pubkey)
            .await
            .expect("read balance after scenario 2");
        assert_eq!(balance_after_2, balance_after_1);

        // Now accept wallet1's held channel open and confirm it finishes opening cleanly.
        wallet1_acceptor
            .respond(&held_open_req, AcceptAction::Accept)
            .await
            .expect("accept wallet1 channel");
        let (opened_state1, cp1, _) = wait_for_final_htlcs(&app, &reg1_hash, amount1_msat, true)
            .await
            .expect("scenario 1 channel opened");
        assert_eq!(opened_state1, "opened");
        assert!(cp1.is_some());

        // --- Scenario 3: Wallet offline, payer refunded ---
        let amount3_sat = 50_000u64;
        let reg3_body = sign_wallet_request(
            &mut wallet2_lnd,
            &wallet2_pubkey,
            "/api/v1/register",
            json!({ "amountSat": amount3_sat, "description": "scenario 3 offline" }),
        )
        .await
        .expect("sign wallet2 register");
        let reg3_resp = http
            .post(format!("{base_url}/api/v1/register"))
            .json(&reg3_body)
            .send()
            .await
            .expect("POST /api/v1/register wallet2");
        assert_eq!(reg3_resp.status(), 200);
        let reg3_json: Value = reg3_resp.json().await.expect("parse reg3 JSON");
        let reg3_payreq = reg3_json["paymentRequest"]
            .as_str()
            .expect("paymentRequest")
            .to_string();
        let reg3_hash = reg3_json["paymentHash"]
            .as_str()
            .expect("paymentHash")
            .to_string();

        // Disconnect wallet2 from Dunder and confirm lnd sees it disconnected.
        dunder_lnd
            .lightning()
            .disconnect_peer(DisconnectPeerRequest {
                pub_key: wallet2_pubkey.clone(),
            })
            .await
            .expect("disconnect wallet2");
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let peers = dunder_lnd
                    .lightning()
                    .list_peers(ListPeersRequest { latest_error: true })
                    .await
                    .expect("ListPeers")
                    .into_inner()
                    .peers;
                if !peers.iter().any(|p| p.pub_key == wallet2_pubkey) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("timed out waiting for wallet2 disconnect");

        // Payer pays -> Dunder sees wallet2 offline, cancels invoice -> payer payment fails.
        let pay3_status = tokio::time::timeout(
            Duration::from_secs(20),
            send_payment_to_completion(payer_lnd.clone(), reg3_payreq),
        )
        .await
        .expect("scenario 3 payment timed out")
        .expect("scenario 3 SendPaymentV2");
        assert_eq!(pay3_status, Some(PaymentStatus::Failed as i32));

        let (paid3, htlc_count3) = wait_for_cancelled(&app, &reg3_hash)
            .await
            .expect("scenario 3 cancelled");
        assert_eq!(paid3, None);
        assert_eq!(
            htlc_count3, 0,
            "cancelled request must have no request_htlc rows"
        );

        let balance_after_3 = channel_local_balance_with_peer_sat(&mut dunder_lnd, &payer_pubkey)
            .await
            .expect("read balance after scenario 3");
        assert_eq!(
            balance_after_3, balance_after_1,
            "dunder balance must be unchanged after cancelled payment"
        );

        // --- Scenario 4: Restart while a payment is held ---
        cluster
            .connect_peer("wallet2", "dunder")
            .await
            .expect("reconnect wallet2 peer");

        // Register one invoice that stays open and one that the payer will pay while Dunder is down,
        // so we can also verify ListInvoices(pending_only=true) returns both OPEN and ACCEPTED with HTLCs.
        let open_body = sign_wallet_request(
            &mut wallet2_lnd,
            &wallet2_pubkey,
            "/api/v1/register",
            json!({ "amountSat": 40_000, "description": "scenario 4 stays open" }),
        )
        .await
        .expect("sign wallet2 open register");
        let open_resp = http
            .post(format!("{base_url}/api/v1/register"))
            .json(&open_body)
            .send()
            .await
            .expect("POST /api/v1/register wallet2 open");
        assert_eq!(open_resp.status(), 200);
        let open_json: Value = open_resp.json().await.expect("parse open JSON");
        let open_payreq = open_json["paymentRequest"]
            .as_str()
            .expect("open paymentRequest")
            .to_string();
        let open_hash = open_json["paymentHash"]
            .as_str()
            .expect("open paymentHash")
            .to_string();

        let amount4_sat = 80_000u64;
        let amount4_msat = (amount4_sat * 1000) as i64;
        let reg4_body = sign_wallet_request(
            &mut wallet2_lnd,
            &wallet2_pubkey,
            "/api/v1/register",
            json!({ "amountSat": amount4_sat, "description": "scenario 4 restart held" }),
        )
        .await
        .expect("sign wallet2 restart register");
        let reg4_resp = http
            .post(format!("{base_url}/api/v1/register"))
            .json(&reg4_body)
            .send()
            .await
            .expect("POST /api/v1/register wallet2 restart");
        assert_eq!(reg4_resp.status(), 200);
        let reg4_json: Value = reg4_resp.json().await.expect("parse reg4 JSON");
        let reg4_payreq = reg4_json["paymentRequest"]
            .as_str()
            .expect("paymentRequest")
            .to_string();
        let reg4_hash = reg4_json["paymentHash"]
            .as_str()
            .expect("paymentHash")
            .to_string();

        // Shut down Dunder before the payer sends the payment.
        app.shutdown()
            .await
            .expect("shutdown dunder before held payment");

        let payer_task = tokio::spawn(send_payment_to_completion(payer_lnd.clone(), reg4_payreq));

        // Wait for lnd to hold the payment in ACCEPTED state.
        let reg4_hash_bytes = dunder::hex::decode(&reg4_hash).expect("decode reg4 hash");
        let held_inv = tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let inv = dunder_lnd
                    .lightning()
                    .lookup_invoice(PaymentHash {
                        r_hash: reg4_hash_bytes.clone(),
                        ..Default::default()
                    })
                    .await
                    .expect("LookupInvoice while held")
                    .into_inner();
                if inv.state == InvoiceState::Accepted as i32 {
                    return inv;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("timed out waiting for payment to be held while Dunder is down");
        assert_eq!(held_inv.state, InvoiceState::Accepted as i32);

        // Verify live lnd wrapper behaviour against real lnd v0.21.8-beta while held:
        // 1. ListInvoices(pending_only=true) returns BOTH open and accepted invoices with populated HTLCs & accept_time > 0.
        // 2. LookupInvoice on an unknown hash returns Ok(None) (gRPC NotFound).
        // 3. LookupHtlcResolution on a held (non-final) HTLC returns Ok(None) (gRPC NotFound).
        let probe_lnd = Lnd::connect(&config.lnd)
            .await
            .expect("connect probe Lnd wrapper");
        let wanted: HashSet<String> = [open_hash.clone(), reg4_hash.clone()].into_iter().collect();
        let pending = probe_lnd
            .list_pending_invoices(1, &wanted)
            .await
            .expect("list_pending_invoices while held");
        let listed_open = pending
            .get(&open_hash)
            .expect("open invoice must appear in ListInvoices(pending_only=true)");
        assert_eq!(listed_open.state, LndInvoiceState::Open);
        let listed_accepted = pending
            .get(&reg4_hash)
            .expect("accepted invoice must appear in ListInvoices(pending_only=true)");
        assert_eq!(listed_accepted.state, LndInvoiceState::Accepted);
        assert!(
            !listed_accepted.htlcs.is_empty(),
            "ListInvoices(pending_only=true) must populate HTLCs on accepted invoices"
        );
        let accepted_htlc = listed_accepted
            .htlcs
            .iter()
            .find(|h| h.state == LndHtlcState::Accepted)
            .expect("at least one ACCEPTED HTLC");
        assert!(
            accepted_htlc.accept_time_secs > 0,
            "accepted hold-invoice HTLC must carry a positive Unix accept_time"
        );
        assert_eq!(
            probe_lnd
                .lookup_invoice(&[0xee; 32])
                .await
                .expect("LookupInvoice unknown hash"),
            InvoiceLookup::NotFound,
            "LookupInvoice must map unknown hash to NotFound"
        );
        assert_eq!(
            probe_lnd
                .lookup_htlc_resolution(accepted_htlc.chan_id, accepted_htlc.htlc_index)
                .await
                .expect("LookupHtlcResolution before final"),
            None,
            "LookupHtlcResolution must map non-final HTLC to None"
        );

        // Balance must still be unchanged while held (not settled yet).
        let balance_while_held =
            channel_local_balance_with_peer_sat(&mut dunder_lnd, &payer_pubkey)
                .await
                .expect("read balance while held");
        assert_eq!(balance_while_held, balance_after_3);

        // Start Dunder again on the same database -> startup pass settles the held payment.
        // From here on the fast timer is slow too, so that scenario 5 can tell a pass that
        // an invoice stream woke from one that the timer started.
        let app = App::start_with_timings(
            config.clone(),
            ChannelTimings::default(),
            PaymentWorkerTimings {
                fast_poll_interval: SLOWED_FAST_POLL_INTERVAL,
                ..payment_timings
            },
        )
        .await
        .expect("restart dunder on same database");
        let restarted_url = format!("http://{}", app.listen_addr());

        let pay4_status = tokio::time::timeout(Duration::from_secs(20), payer_task)
            .await
            .expect("scenario 4 payment timed out after restart")
            .expect("payer task join")
            .expect("scenario 4 SendPaymentV2");
        assert_eq!(pay4_status, Some(PaymentStatus::Succeeded as i32));

        let (state4, cp4, htlcs4) = wait_for_final_htlcs(&app, &reg4_hash, amount4_msat, true)
            .await
            .expect("scenario 4 settled, final, and opened");
        assert_eq!(state4, "opened");
        assert!(cp4.is_some());
        let htlc4_sum: i64 = htlcs4.iter().map(|(_, _, amt, _)| *amt).sum();
        assert_eq!(htlc4_sum, amount4_msat);

        let balance_after_4 = channel_local_balance_with_peer_sat(&mut dunder_lnd, &payer_pubkey)
            .await
            .expect("read balance after scenario 4");
        assert_eq!(
            balance_after_4,
            initial_balance_sat + amount1_sat as i64 + amount4_sat as i64,
            "dunder channel balance must rise by exactly the two settled invoice amounts"
        );

        // Confirm check-status for wallet2 reflects opened (reg4), registered (open), and cancelled (reg3).
        let status2_body = sign_wallet_request(
            &mut wallet2_lnd,
            &wallet2_pubkey,
            "/api/v1/check-status",
            json!({}),
        )
        .await
        .expect("sign wallet2 check-status");
        let status2_resp = http
            .post(format!("{restarted_url}/api/v1/check-status"))
            .json(&status2_body)
            .send()
            .await
            .expect("POST /api/v1/check-status wallet2");
        assert_eq!(status2_resp.status(), 200);
        let status2_json: Value = status2_resp.json().await.expect("parse status2");
        let reqs2 = status2_json["requests"]
            .as_array()
            .expect("wallet2 requests");
        assert_eq!(reqs2.len(), 3);
        let state_of = |hash: &str| {
            reqs2
                .iter()
                .find(|r| r["paymentHash"] == hash)
                .expect("request present")["state"]
                .as_str()
                .expect("state string")
                .to_string()
        };
        assert_eq!(state_of(&reg4_hash), "opened");
        assert_eq!(state_of(&open_hash), "registered");
        assert_eq!(state_of(&reg3_hash), "cancelled");

        // --- Scenario 5: Dropped stream reconnects and still handles a later payment ---
        // `open_hash` (40,000 sat) is still registered and unpaid, with a live stream and
        // the worker sleeping on the 1-hour slow timer. Sever Dunder's TCP connection to
        // lnd so the stream fails, wait for the stream to reconnect and return to live,
        // then pay the invoice and confirm it still completes promptly.
        tokio::time::sleep(Duration::from_millis(200)).await;
        let messages_before_drop = app.lnd().invoice_stream_messages();
        let dropped = lnd_proxy.drop_connections().await;
        assert!(
            dropped >= 1,
            "expected at least one active lnd gRPC connection to drop"
        );

        // The old stream is gone, so the next message can only come from a stream opened
        // after the drop: lnd sends the invoice's current state first.
        tokio::time::timeout(Duration::from_secs(20), async {
            while app.lnd().invoice_stream_messages() == messages_before_drop {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("no invoice stream message after the connection was dropped");
        // Let the pass that message woke finish, so the worker is waiting again.
        tokio::time::sleep(Duration::from_millis(500)).await;
        let messages_before_payment = app.lnd().invoice_stream_messages();

        let amount5_sat = 40_000u64;
        let amount5_msat = (amount5_sat * 1000) as i64;
        let pay5_started = Instant::now();
        let pay5_task = tokio::spawn(send_payment_to_completion(
            payer_lnd.clone(),
            open_payreq,
        ));

        // Going from `registered` to `settled` takes two passes: one settles the held
        // payment, the next sees lnd report it settled. On the timer alone the second
        // starts a fast interval after the first, so a shorter gap means the re-opened
        // stream woke the worker. Only Dunder's own two passes are timed, not the payer.
        let settled_after = tokio::time::timeout(Duration::from_secs(20), async {
            let mut last_registered = Instant::now();
            loop {
                let hash = open_hash.clone();
                let state: String = app
                    .db()
                    .call(move |conn| {
                        Ok(conn.query_row(
                            "SELECT state FROM channel_request WHERE payment_hash = ?1",
                            [hash],
                            |row| row.get(0),
                        )?)
                    })
                    .await
                    .expect("read scenario 5 state");
                if state == "settled" || state == "opened" {
                    return last_registered.elapsed();
                }
                if state == "registered" {
                    last_registered = Instant::now();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("scenario 5 request never settled");
        assert!(
            app.lnd().invoice_stream_messages() > messages_before_payment,
            "scenario 5: the re-opened stream reported nothing about the payment"
        );
        assert!(
            settled_after < SLOWED_FAST_POLL_INTERVAL / 2,
            "scenario 5: {settled_after:?} from registered to settled; the invoice stream did not wake the worker"
        );

        let pay5_status = tokio::time::timeout(Duration::from_secs(20), pay5_task)
            .await
            .expect("scenario 5 payment timed out after stream drop")
            .expect("scenario 5 payment task")
            .expect("scenario 5 SendPaymentV2");
        assert_eq!(pay5_status, Some(PaymentStatus::Succeeded as i32));

        let (state5, cp5, htlcs5) = wait_for_final_htlcs(&app, &open_hash, amount5_msat, true)
            .await
            .expect("scenario 5 settled, final, and opened after stream drop");
        eprintln!(
            "scenario 5 (after stream drop): registered to settled in {settled_after:?}, opened {:?} after paying, state={state5}",
            pay5_started.elapsed()
        );
        assert_eq!(state5, "opened");
        assert!(cp5.is_some());
        let htlc5_sum: i64 = htlcs5.iter().map(|(_, _, amt, _)| *amt).sum();
        assert_eq!(htlc5_sum, amount5_msat);

        let balance_after_5 = channel_local_balance_with_peer_sat(&mut dunder_lnd, &payer_pubkey)
            .await
            .expect("read balance after scenario 5");
        assert_eq!(
            balance_after_5,
            initial_balance_sat + amount1_sat as i64 + amount4_sat as i64 + amount5_sat as i64,
            "dunder channel balance must rise by the third settled invoice amount too"
        );

        wallet1_acceptor.stop().await;
        wallet2_acceptor.stop().await;
        app.shutdown().await.expect("clean final shutdown");
        lnd_proxy.stop().await;
        cluster
    })
    .await;
}
