use std::collections::HashSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use dunder::channels::ChannelTimings;
use dunder::db::HtlcResolution;
use dunder::lnd::{InvoiceLookup, Lnd, LndHtlcState, LndInvoiceState};
use dunder::payments::PaymentWorkerTimings;
use dunder::{App, AppHandle};
use dunder_e2e::{
    AcceptAction, AutoChannelAcceptor, ManualChannelAcceptor, TempDir, TwoHopForward,
    dunder_lnd_node, send_two_hop_forward, sign_wallet_request, wallet_lnd_node, with_cluster,
    write_dunder_config,
};
use lnd_grpc_rust::LndClient;
use lnd_grpc_rust::lnrpc::failure::FailureCode;
use lnd_grpc_rust::lnrpc::htlc_attempt::HtlcStatus;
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
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

struct ProxiedConn {
    handle: JoinHandle<()>,
    freeze_tx: oneshot::Sender<oneshot::Sender<Instant>>,
}

/// Transparent loopback TCP forwarder placed in front of Dunder's lnd gRPC port so tests
/// can either forcibly sever active HTTP/2 connections (`drop_connections`) or freeze them
/// silently (`freeze_connections`) without closing the side towards Dunder, while keeping
/// TLS verified end-to-end and serving new connections normally.
struct TcpProxy {
    listen_addr: String,
    active_conns: Arc<Mutex<Vec<ProxiedConn>>>,
    frozen_handles: Arc<Mutex<Vec<JoinHandle<()>>>>,
    total_accepted: Arc<AtomicU64>,
    accept_task: JoinHandle<()>,
}

impl TcpProxy {
    async fn start(upstream: String) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let listen_addr = listener.local_addr()?.to_string();
        let active_conns: Arc<Mutex<Vec<ProxiedConn>>> = Arc::new(Mutex::new(Vec::new()));
        let frozen_handles: Arc<Mutex<Vec<JoinHandle<()>>>> = Arc::new(Mutex::new(Vec::new()));
        let total_accepted = Arc::new(AtomicU64::new(0));
        let conns_for_accept = Arc::clone(&active_conns);
        let accepted_for_task = Arc::clone(&total_accepted);

        let accept_task = tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = listener.accept().await else {
                    break;
                };
                accepted_for_task.fetch_add(1, Ordering::Release);
                let upstream = upstream.clone();
                let (freeze_tx, freeze_rx) = oneshot::channel::<oneshot::Sender<Instant>>();
                let handle = tokio::spawn(async move {
                    let Ok(mut server) = TcpStream::connect(&upstream).await else {
                        return;
                    };
                    tokio::select! {
                        biased;
                        Ok(ack_tx) = freeze_rx => {
                            // Stop copying in both directions and close the upstream side
                            // so lnd releases the old interceptor stream, while keeping
                            // Dunder's socket open and silent (no FIN/RST) until this task
                            // is aborted on proxy shutdown.
                            let stopped_at = Instant::now();
                            drop(server);
                            let _ = ack_tx.send(stopped_at);
                            std::future::pending::<()>().await;
                            drop(client);
                        }
                        _ = tokio::io::copy_bidirectional(&mut client, &mut server) => {}
                    }
                });
                let mut guard = conns_for_accept
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.retain(|c| !c.handle.is_finished());
                guard.push(ProxiedConn { handle, freeze_tx });
            }
        });

        Ok(Self {
            listen_addr,
            active_conns,
            frozen_handles,
            total_accepted,
            accept_task,
        })
    }

    fn addr(&self) -> &str {
        &self.listen_addr
    }

    fn accepted_connections(&self) -> u64 {
        self.total_accepted.load(Ordering::Acquire)
    }

    /// Freezes every currently active TCP connection: stops copying bytes in both
    /// directions and closes the upstream side toward lnd, while holding Dunder's side
    /// open and silent until [`Self::stop`] or [`Self::drop_connections`]. New
    /// connections accepted afterwards are forwarded normally. Returns how many live
    /// connections were frozen and when the first of them stopped forwarding (the time
    /// of the call if there was none).
    async fn freeze_connections(&self) -> (usize, Instant) {
        let called_at = Instant::now();
        let conns: Vec<ProxiedConn> = {
            let mut guard = self
                .active_conns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        let mut acks = Vec::new();
        let mut parked = Vec::new();
        for conn in conns {
            if conn.handle.is_finished() {
                continue;
            }
            let (ack_tx, ack_rx) = oneshot::channel();
            if conn.freeze_tx.send(ack_tx).is_ok() {
                acks.push(ack_rx);
                parked.push(conn.handle);
            }
        }
        // Only a connection that acknowledged was frozen: a task still connecting to lnd
        // can end without one.
        let mut frozen = 0;
        let mut first_stopped_at = None;
        for ack_rx in acks {
            if let Ok(stopped_at) = ack_rx.await {
                frozen += 1;
                first_stopped_at =
                    Some(first_stopped_at.map_or(stopped_at, |t: Instant| t.min(stopped_at)));
            }
        }
        let mut frozen_guard = self
            .frozen_handles
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        frozen_guard.extend(parked);
        (frozen, first_stopped_at.unwrap_or(called_at))
    }

    /// Aborts every forwarded (active and frozen) TCP connection and waits for all tasks
    /// to exit so the sockets are closed before returning. Returns how many live
    /// connections were dropped.
    async fn drop_connections(&self) -> usize {
        let active: Vec<JoinHandle<()>> = {
            let mut guard = self
                .active_conns
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
                .into_iter()
                .map(|c| c.handle)
                .collect()
        };
        let frozen: Vec<JoinHandle<()>> = {
            let mut guard = self
                .frozen_handles
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut *guard)
        };
        let mut dropped = 0;
        for handle in active.iter().chain(frozen.iter()) {
            if !handle.is_finished() {
                dropped += 1;
            }
            handle.abort();
        }
        for handle in active.into_iter().chain(frozen) {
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

fn stream_driven_payment_timings() -> PaymentWorkerTimings {
    PaymentWorkerTimings {
        fast_poll_interval: Duration::from_millis(100),
        // Set very long so that no scenario can pass by leaning on the slow timer. (Dunder
        // caps it at half of `invoice.maxHoldSecs`, which is still longer than any wait in
        // this test.)
        slow_poll_interval: Duration::from_secs(3600),
    }
}

fn fast_channel_timings() -> ChannelTimings {
    ChannelTimings {
        poll_interval: Duration::from_millis(100),
        ..ChannelTimings::default()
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
/// 5. Dunder's connections to lnd are dropped while an invoice is unpaid -> the stream is
///    re-opened, and its message about a later payment wakes the worker long before the slow
///    timer would.
/// 6. Dunder's connections to lnd go silent without closing (frozen proxy) -> HTTP/2
///    keepalive tears down the dead connections and reconnects so the node-policy HTLC
///    interceptor rejects public-to-public forwards again within 60 s.
#[tokio::test]
async fn payment_lifecycle_settle_refuse_cancel_and_restart_recovery() {
    let nodes = [
        dunder_lnd_node("dunder"),
        wallet_lnd_node("wallet1"),
        wallet_lnd_node("wallet2"),
        NodeConfig::new("payer"),
        // Public-only peer for scenario 6 (keepalive recovery of the node-policy interceptor).
        NodeConfig::new("router"),
    ];

    with_cluster(nodes, |cluster| async move {
        let temp_dir = TempDir::new("payments").expect("create temp dir");

        cluster
            .fund_nodes_with_amount(["dunder", "dunder", "dunder", "dunder", "payer"], 0.1)
            .await
            .expect("fund dunder (4 UTXOs) and payer");
        cluster
            .open_channel_with_amount("payer", "dunder", 500_000)
            .await
            .expect("open confirmed payer -> dunder channel");
        cluster
            .connect_peers(&[("wallet1", "dunder"), ("wallet2", "dunder")])
            .await
            .expect("connect wallet1 and wallet2 peers");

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
        let router_pubkey = cluster
            .node("router")
            .expect("router node")
            .lnd()
            .public_key
            .clone();

        let (mut config, _config_path) = write_dunder_config(&cluster, "dunder", temp_dir.path())
            .await
            .expect("write dunder config");
        let lnd_proxy = TcpProxy::start(config.lnd.grpc_address.clone())
            .await
            .expect("start lnd TCP proxy");
        config.lnd.grpc_address = lnd_proxy.addr().to_string();

        let payment_timings = stream_driven_payment_timings();
        let channel_timings = fast_channel_timings();
        let app = App::start_with_timings(config.clone(), channel_timings, payment_timings)
            .await
            .expect("start dunder");
        let base_url = format!("http://{}", app.listen_addr());

        let clients = cluster.connect_nodes().await.expect("connect lnd clients");
        let mut dunder_lnd = clients.get_cloned("dunder").expect("dunder client");
        let mut wallet1_lnd = clients.get_cloned("wallet1").expect("wallet1 client");
        let mut wallet2_lnd = clients.get_cloned("wallet2").expect("wallet2 client");
        let mut payer_lnd = clients.get_cloned("payer").expect("payer client");
        let mut router_lnd = clients.get_cloned("router").expect("router client");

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
        let app = App::start_with_timings(config.clone(), channel_timings, payment_timings)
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
        // the worker on the slow timer (capped at half of `maxHoldSecs`). Sever Dunder's
        // TCP connections to lnd so the stream fails, wait for a new stream to deliver,
        // then pay the invoice and check that the stream's message wakes the worker.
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
        // The stream is live again. Whether or not its message woke the worker, within one
        // fast interval a pass has seen that and gone back to the slow timer: this request
        // is the only active one, and it is waiting on a live stream. The extra second covers
        // the gap between passes and the time a pass takes, which do not shrink with the
        // fast interval.
        tokio::time::sleep(payment_timings.fast_poll_interval + Duration::from_secs(1)).await;
        let slow_timer = payment_timings
            .bounded_by_hold_limit(config.invoice.max_hold_secs)
            .slow_poll_interval;
        let messages_before_payment = app.lnd().invoice_stream_messages();

        let amount5_sat = 40_000u64;
        let amount5_msat = (amount5_sat * 1000) as i64;
        let pay5_started = Instant::now();
        let pay5_task = tokio::spawn(send_payment_to_completion(
            payer_lnd.clone(),
            open_payreq,
        ));

        // The worker is on the slow timer, which is most of `slow_timer` away. The request
        // can leave `registered` sooner only if the stream's message about the held
        // payment woke the worker. The limit is a third of the slow timer: far more than a
        // payment and a pass take, far less than the timer has left.
        let noticed_after = tokio::time::timeout(Duration::from_secs(20), async {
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
                if state != "registered" {
                    return pay5_started.elapsed();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("scenario 5: the held payment was not noticed");
        assert!(
            app.lnd().invoice_stream_messages() > messages_before_payment,
            "scenario 5: the re-opened stream reported nothing about the payment"
        );
        assert!(
            noticed_after < slow_timer / 3,
            "scenario 5: payment noticed after {noticed_after:?}; the invoice stream did not wake the worker"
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
            "scenario 5 (after stream drop): payment noticed after {noticed_after:?}, opened after {:?}, state={state5}",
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

        // --- Scenario 6 (M8b keepalive): silent/frozen lnd connection recovers ---
        //
        // What lnd v0.21.8-beta does while the interceptor connection is silent (verified in
        // `lnrpc/routerrpc/router_server.go`, `lnrpc/routerrpc/forward_interceptor.go`,
        // `htlcswitch/interceptable_switch.go`, `htlcswitch/held_htlc_set.go`, and `config.go`):
        // - While lnd's side of the TCP connection is still open (before lnd's server-side
        //   keepalive fires after `grpc.server-ping-time=1m` + `grpc.server-ping-timeout=20s`
        //   = up to 80 s), `forwardInterceptorActive` stays 1 (new `HtlcInterceptor` calls
        //   fail with `interceptor already exists`) and lnd holds every intercepted forward in
        //   `heldHtlcSet` waiting for an answer on the stalled stream until the stream drops
        //   or the HTLC reaches `auto_fail_height`.
        // - Once lnd's side of the stream closes (here `freeze_connections` closes the
        //   upstream socket while keeping Dunder's socket open and silent, modeling a
        //   half-open fault where Dunder receives no FIN/RST):
        //   - Without `--requireinterceptor` (default): `setInterceptor(nil)` calls
        //     `heldHtlcSet.releaseAllOffChainHeld()` to resume held off-chain forwards and
        //     forwards new HTLCs normally without the policy until a new interceptor registers.
        //   - With `--requireinterceptor`: `setInterceptor(nil)` retains already-held forwards
        //     (replaying them when an interceptor reconnects) and `forwardOffChain` fails new
        //     non-replay forwards immediately with `TEMPORARY_CHANNEL_FAILURE`.
        //
        // Without HTTP/2 keepalive on Dunder's gRPC connections, Dunder's frozen sockets stay
        // open indefinitely, the interceptor never reconnects, and public-to-public forwards
        // keep succeeding past the 60 s bound. With keepalive (20 s interval + 10 s timeout,
        // `while_idle=false`), `stream_client` tears down after ~30 s and reconnects after 1 s
        // backoff. `client` is pinged only while a call is open on it; the test makes one
        // such call (see below), so its frozen connection is torn down at about the same
        // time, and the policy refuses forwards again after about 32 s (< 60 s).
        assert!(
            config.node_policy.reject_public_to_public_forwards,
            "scenario 6 requires node policy enabled"
        );
        cluster
            .open_channel_with_amount("dunder", "router", 200_000)
            .await
            .expect("open confirmed public dunder -> router channel");

        let dunder_pubkey = app.node_info().identity_pubkey.clone();
        let pub_in_chan = payer_lnd
            .lightning()
            .list_channels(ListChannelsRequest {
                peer: dunder::hex::decode(&dunder_pubkey).expect("decode dunder pubkey"),
                ..Default::default()
            })
            .await
            .expect("list payer channels")
            .into_inner()
            .channels
            .into_iter()
            .find(|ch| !ch.private && ch.active && ch.local_balance >= 50_000)
            .expect("active public payer -> dunder channel");

        let pub_out_chan = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let chans = dunder_lnd
                    .lightning()
                    .list_channels(ListChannelsRequest {
                        peer: dunder::hex::decode(&router_pubkey).expect("decode router pubkey"),
                        ..Default::default()
                    })
                    .await
                    .expect("list dunder -> router channels")
                    .into_inner()
                    .channels;
                if let Some(ch) = chans
                    .into_iter()
                    .find(|ch| !ch.private && ch.active && ch.local_balance >= 50_000)
                {
                    return ch;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("timed out waiting for active public dunder -> router channel");

        let block_height = app.lnd().block_height().await.expect("block height");
        let is_policy_rejection = |attempt: &lnd_grpc_rust::lnrpc::HtlcAttempt| {
            attempt.status == HtlcStatus::Failed as i32
                && attempt.failure.as_ref().is_some_and(|f| {
                    f.code == FailureCode::TemporaryChannelFailure as i32
                        && f.failure_source_index == 1
                })
        };

        // 1. Before freezing: public-to-public forward is refused by Dunder's interceptor.
        let before_freeze = send_two_hop_forward(
            &mut payer_lnd,
            &mut router_lnd,
            TwoHopForward {
                dunder_pub: &dunder_pubkey,
                recipient_pub: &router_pubkey,
                in_chan_id: pub_in_chan.chan_id,
                out_chan_id: pub_out_chan.chan_id,
                amount_sat: 1_000,
                block_height,
            },
        )
        .await
        .expect("send pre-freeze forward");
        assert!(
            is_policy_rejection(&before_freeze),
            "public-to-public forward must be refused before freeze, got: {before_freeze:?}"
        );

        // 2. Freeze all proxy connections (Dunder's sockets stay open and silent).
        let conns_before_freeze = lnd_proxy.accepted_connections();
        // `freeze_started` is when the first connection stopped forwarding, as the proxy
        // itself recorded it: the 60 s below run from the freeze, however long this task
        // waits before or after it.
        let (frozen_count, freeze_started) = lnd_proxy.freeze_connections().await;
        // Both of Dunder's connections must be among the frozen ones: the one for single
        // calls and the one for streams. (If they ever shared a connection, one recovery
        // would look like two.)
        assert!(
            frozen_count >= 2,
            "expected both of Dunder's lnd gRPC connections to be frozen, froze {frozen_count}"
        );

        // The connection for single calls is pinged only while a call is open on it. Left to
        // itself, the first such call would be the interceptor's channel list after it has
        // reconnected (about 31 s in), and that connection would be replaced about 10 s later.
        // One call that is open when the connection has been quiet for 20 s (it gives up at
        // `callTimeoutSecs`, 15 s here) makes both connections time out together instead.
        let quiet_call = {
            let lnd = app.lnd().clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(8)).await;
                lnd.block_height().await
            })
        };

        // Confirm lnd released the old interceptor during the gap (without --requireinterceptor,
        // a forward succeeds while Dunder's side is still parked on the silent socket).
        let during_gap = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let attempt = send_two_hop_forward(
                    &mut payer_lnd,
                    &mut router_lnd,
                    TwoHopForward {
                        dunder_pub: &dunder_pubkey,
                        recipient_pub: &router_pubkey,
                        in_chan_id: pub_in_chan.chan_id,
                        out_chan_id: pub_out_chan.chan_id,
                        amount_sat: 1_000,
                        block_height,
                    },
                )
                .await
                .expect("send during-gap forward");
                if attempt.status == HtlcStatus::Succeeded as i32 {
                    return attempt;
                }
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        })
        .await
        .expect("expected forward to succeed while interceptor connection is frozen");
        assert_eq!(during_gap.status, HtlcStatus::Succeeded as i32);

        // 3. Poll until keepalive closes the frozen connections, Dunder reconnects over new
        // TCP connections, and the public-to-public forward is refused again, within 60 s
        // of the freeze (not of the end of the check above).
        let recovery_deadline =
            tokio::time::Instant::from_std(freeze_started + Duration::from_secs(60));
        let recovered_after = tokio::time::timeout_at(recovery_deadline, async {
            loop {
                tokio::time::sleep(Duration::from_millis(1_500)).await;
                let attempt = send_two_hop_forward(
                    &mut payer_lnd,
                    &mut router_lnd,
                    TwoHopForward {
                        dunder_pub: &dunder_pubkey,
                        recipient_pub: &router_pubkey,
                        in_chan_id: pub_in_chan.chan_id,
                        out_chan_id: pub_out_chan.chan_id,
                        amount_sat: 1_000,
                        block_height,
                    },
                )
                .await
                .expect("send recovery probe forward");
                if is_policy_rejection(&attempt) {
                    return freeze_started.elapsed();
                }
            }
        })
        .await
        .expect(
            "scenario 6: node-policy interceptor did not recover from frozen lnd connection within 60s",
        );
        // The deadline above is checked only when the probe is not ready: a probe that
        // finishes late on a stalled runner would still be returned.
        assert!(
            recovered_after <= Duration::from_secs(60),
            "scenario 6: policy enforced again only after {recovered_after:?}"
        );
        // The policy cannot refuse again before both connections were replaced: the stream
        // for the interceptor, and the single-call connection for its channel list.
        assert!(
            lnd_proxy.accepted_connections() >= conns_before_freeze + 2,
            "expected Dunder to replace both frozen connections, accepted {} -> {}",
            conns_before_freeze,
            lnd_proxy.accepted_connections()
        );
        assert!(
            quiet_call.await.expect("join quiet call").is_err(),
            "a call on the frozen connection must fail, not hang or succeed"
        );
        eprintln!(
            "scenario 6 (keepalive freeze recovery): policy enforced again after {recovered_after:?} (frozen={frozen_count}, conns {}->{})",
            conns_before_freeze,
            lnd_proxy.accepted_connections()
        );

        wallet1_acceptor.stop().await;
        wallet2_acceptor.stop().await;
        app.shutdown().await.expect("clean final shutdown");
        lnd_proxy.stop().await;
        cluster
    })
    .await;
}
