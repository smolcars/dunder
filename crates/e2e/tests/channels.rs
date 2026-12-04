use std::collections::HashMap;
use std::time::{Duration, Instant};

use dunder::admin::auth::hash_session_token;
use dunder::channels::{ChannelTimings, attempt_memo};
use dunder::config::Config;
use dunder::db::{
    Db, FailureKind, HtlcResolution, HtlcResolutionUpdate, InsertRequestOutcome,
    NewChannelOpenAttempt, NewChannelRequest, NewRequestHtlc, OpenAttemptState, RequestKind,
    RequestState, TransitionDetails,
};
use dunder::preimage::Preimage;
use dunder::{App, AppHandle};
use dunder_e2e::{
    AcceptAction, AutoChannelAcceptor, ManualChannelAcceptor, TempDir, TestCluster,
    dunder_lnd_node, fast_payment_timings, sign_wallet_request, wallet_lnd_node, with_cluster,
    write_dunder_config,
};
use lnd_grpc_rust::LndClient;
use lnd_grpc_rust::lnrpc::failure::FailureCode;
use lnd_grpc_rust::lnrpc::htlc_attempt::HtlcStatus;
use lnd_grpc_rust::lnrpc::payment::PaymentStatus;
use lnd_grpc_rust::lnrpc::{
    Channel, CommitmentType, DisconnectPeerRequest, Hop, Invoice, ListChannelsRequest,
    ListPeersRequest, MppRecord, OpenChannelRequest, PendingChannelsRequest, Route,
    WalletBalanceRequest,
};
use lnd_grpc_rust::routerrpc::{SendPaymentRequest, SendToRouteRequest};
use reqwest::Client;
use serde_json::{Value, json};
use spawn_lnd::NodeConfig;

/// How long a check that the worker does NOT open a channel watches for one. A wrong open
/// needs several lnd calls and a funding flow before it shows, and that time does not shrink
/// with the worker's poll interval. So this is a fixed time, not a number of poll intervals.
const NO_OPEN_WATCH: Duration = Duration::from_millis(800);

/// Rejected release delay for scenario 6, which opens a channel from the wallet while an
/// attempt is unresolved: that channel must show on Dunder's node before the worker may
/// release the attempt. On `master` the worker looked every 200 ms after a two-second delay;
/// it now looks every 50 ms, so this scenario gets a longer delay of its own.
const SCENARIO_6_REJECTED_RELEASE_DELAY_SECS: u64 = 3;

type DynResult<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

fn test_channel_timings() -> ChannelTimings {
    ChannelTimings {
        rejected_release_delay_secs: 2,
        ambiguous_release_delay_secs: 2,
        // Scenario 3 must have the wallet back online at least a whole second before
        // `retryAtUnix`, with whole-second timestamps, to show that it is the backoff that
        // holds the retry off. Five seconds leave it three for that, as `master` had.
        backoff_base_secs: 5,
        backoff_cap_secs: 20,
        backoff_lookback_secs: 3_600,
        open_call_deadline: Duration::from_secs(30),
        poll_interval: Duration::from_millis(50),
        unknown_recheck_interval: Duration::from_millis(50),
        guard_recheck_interval: Duration::from_millis(50),
        stuck_recheck_interval: Duration::from_secs(2),
        offline_settle: Duration::from_millis(100),
    }
}

struct TestCtx {
    cluster: TestCluster,
    config: Config,
    timings: ChannelTimings,
    http: Client,
    dunder_lnd: LndClient,
    payer_lnd: LndClient,
    wallet1_lnd: LndClient,
    wallet2_lnd: LndClient,
    wallet3_lnd: LndClient,
    wallet4_lnd: LndClient,
    router_lnd: LndClient,
    wallet1_pub: String,
    wallet2_pub: String,
    wallet3_pub: String,
    wallet4_pub: String,
    router_pub: String,
}

async fn send_payment(
    mut payer_lnd: LndClient,
    payment_request: String,
    max_parts: u32,
    max_shard_size_msat: u64,
) -> Result<Option<i32>, lnd_grpc_rust::LndClientError> {
    let mut stream = payer_lnd
        .router()
        .send_payment_v2(SendPaymentRequest {
            payment_request,
            timeout_seconds: 60,
            fee_limit_sat: 10_000,
            max_parts,
            max_shard_size_msat,
            ..Default::default()
        })
        .await?
        .into_inner();

    while let Some(update) = stream.message().await? {
        if update.status == PaymentStatus::Succeeded as i32
            || update.status == PaymentStatus::Failed as i32
        {
            if update.status == PaymentStatus::Failed as i32 {
                eprintln!("send_payment failed: reason={}", update.failure_reason);
            }
            return Ok(Some(update.status));
        }
    }
    Ok(None)
}

async fn list_channels_with_peer(
    client: &mut LndClient,
    peer_pubkey: &str,
) -> Result<Vec<Channel>, lnd_grpc_rust::LndClientError> {
    let resp = client
        .lightning()
        .list_channels(ListChannelsRequest {
            active_only: false,
            ..Default::default()
        })
        .await?
        .into_inner();
    Ok(resp
        .channels
        .into_iter()
        .filter(|ch| ch.remote_pubkey == peer_pubkey)
        .collect())
}

async fn wait_for_channel_count(
    client: &mut LndClient,
    peer_pubkey: &str,
    expected: usize,
) -> DynResult<Vec<Channel>> {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let chans = list_channels_with_peer(client, peer_pubkey).await?;
            if chans.len() == expected {
                return Ok::<_, lnd_grpc_rust::LndClientError>(chans);
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await?
    .map_err(Into::into)
}

async fn total_onchain_balance_sat(
    client: &mut LndClient,
) -> Result<i64, lnd_grpc_rust::LndClientError> {
    let wb = client
        .lightning()
        .wallet_balance(WalletBalanceRequest {
            account: "default".to_string(),
            min_confs: 1,
        })
        .await?
        .into_inner();
    Ok(wb.total_balance)
}

async fn total_all_channels_local_and_commit_sat(
    client: &mut LndClient,
) -> Result<(i64, i64), lnd_grpc_rust::LndClientError> {
    let resp = client
        .lightning()
        .list_channels(ListChannelsRequest {
            active_only: false,
            ..Default::default()
        })
        .await?
        .into_inner();
    let local: i64 = resp.channels.iter().map(|c| c.local_balance).sum();
    let commit_and_anchors: i64 = resp
        .channels
        .iter()
        .map(|c| {
            if c.initiator {
                c.capacity - c.local_balance - c.remote_balance
            } else {
                0
            }
        })
        .sum();
    Ok((local, commit_and_anchors))
}

async fn wait_for_request_opened(
    app: &AppHandle,
    payment_hash: &str,
    timeout: Duration,
) -> DynResult<(i64, String, String)> {
    tokio::time::timeout(timeout, async {
        loop {
            let hash = payment_hash.to_string();
            let row = app
                .db()
                .call(move |conn| {
                    let (req_id, state, cp): (i64, String, Option<String>) = conn.query_row(
                        "SELECT id, state, channel_point FROM channel_request WHERE payment_hash = ?1",
                        [hash],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )?;
                    let attempt_id: Option<String> = conn
                        .query_row(
                            "SELECT id FROM channel_open_attempt WHERE request_id = ?1 AND state = 'opened'",
                            [req_id],
                            |row| row.get(0),
                        )
                        .ok();
                    Ok((req_id, state, cp, attempt_id))
                })
                .await?;
            if row.1 == "opened"
                && let (Some(cp), Some(attempt_id)) = (row.2, row.3)
            {
                return Ok((row.0, cp, attempt_id));
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await?
}

async fn post_claim(
    http: &Client,
    base_url: &str,
    wallet_lnd: &mut LndClient,
    wallet_pubkey: &str,
) -> DynResult<Value> {
    let body = sign_wallet_request(wallet_lnd, wallet_pubkey, "/api/v1/claim", json!({})).await?;
    let resp = http
        .post(format!("{base_url}/api/v1/claim"))
        .json(&body)
        .send()
        .await?;
    assert_eq!(resp.status(), 200);
    let json: Value = resp.json().await?;
    assert_eq!(json["status"], "OK");
    Ok(json)
}

async fn register_receive(
    http: &Client,
    base_url: &str,
    wallet_lnd: &mut LndClient,
    wallet_pubkey: &str,
    amount_sat: u64,
    description: &str,
) -> DynResult<Value> {
    let body = sign_wallet_request(
        wallet_lnd,
        wallet_pubkey,
        "/api/v1/register",
        json!({ "amountSat": amount_sat, "description": description }),
    )
    .await?;
    let resp = http
        .post(format!("{base_url}/api/v1/register"))
        .json(&body)
        .send()
        .await?;
    assert_eq!(resp.status(), 200);
    let json: Value = resp.json().await?;
    assert_eq!(json["status"], "OK");
    Ok(json)
}

fn json_str(val: &Value, key: &str) -> DynResult<String> {
    val[key]
        .as_str()
        .map(ToString::to_string)
        .ok_or_else(|| format!("missing string key {key:?} in {val}").into())
}

async fn scenario_1_max_amount_and_idempotency(
    ctx: &mut TestCtx,
    mut app: AppHandle,
) -> DynResult<AppHandle> {
    let started = Instant::now();
    let w1_acceptor =
        AutoChannelAcceptor::start(ctx.wallet1_lnd.clone(), AcceptAction::Accept).await?;
    let base_url = format!("http://{}", app.listen_addr());

    let reg1 = register_receive(
        &ctx.http,
        &base_url,
        &mut ctx.wallet1_lnd,
        &ctx.wallet1_pub,
        200_000,
        "scenario 1 max amount",
    )
    .await?;
    assert_eq!(reg1["capacitySat"], 210_000);
    assert_eq!(reg1["pushSat"], 200_000);
    assert_eq!(reg1["feeSat"], 0);
    let reg1_payreq = json_str(&reg1, "paymentRequest")?;
    let reg1_hash = json_str(&reg1, "paymentHash")?;

    let pay1 = send_payment(ctx.payer_lnd.clone(), reg1_payreq, 1, 0).await?;
    assert_eq!(pay1, Some(PaymentStatus::Succeeded as i32));

    let (_req1_id, cp1, attempt1_id) =
        wait_for_request_opened(&app, &reg1_hash, Duration::from_secs(20)).await?;

    // Wait until both Dunder and wallet1 report the zero-conf channel as active
    // (`OpenChannelSync` returns on `ChanPending`, just before `channel_ready` completes).
    let (ch1, w1_ch) = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let d = list_channels_with_peer(&mut ctx.dunder_lnd, &ctx.wallet1_pub).await?;
            let w = list_channels_with_peer(&mut ctx.wallet1_lnd, &app.node_info().identity_pubkey)
                .await?;
            if d.len() == 1 && w.len() == 1 && d[0].active && w[0].active {
                return Ok::<_, lnd_grpc_rust::LndClientError>((d[0].clone(), w[0].clone()));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await??;

    assert_eq!(ch1.channel_point, cp1);
    assert!(ch1.private, "opened channel must be private");
    assert_eq!(ch1.capacity, 210_000);
    assert_eq!(ch1.remote_balance, 200_000);
    assert_eq!(ch1.commitment_type, CommitmentType::SimpleTaproot as i32);
    assert_eq!(ch1.memo, attempt_memo(&attempt1_id));
    assert!(ch1.active, "zero-conf channel must be active immediately");
    assert!(
        ch1.local_balance > 0 && ch1.local_balance < 10_000,
        "Dunder's side should be 10,000 sat minus commit fee and anchors, got local_balance={} commit_fee={}",
        ch1.local_balance,
        ch1.commit_fee
    );
    assert_eq!(w1_ch.local_balance, 200_000);

    // Prove the tightest-margin zero-conf channel is immediately usable in both directions.
    // On a brand-new zero-conf channel, lnd adds the channel edge to the local routing graph
    // asynchronously just after `active = true`, so retry briefly until the edge is visible.
    let probe_inv = ctx
        .dunder_lnd
        .lightning()
        .add_invoice(Invoice {
            value: 5_000,
            memo: "usability probe".to_string(),
            private: true,
            ..Default::default()
        })
        .await?
        .into_inner()
        .payment_request;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if send_payment(ctx.wallet1_lnd.clone(), probe_inv.clone(), 1, 0).await?
                == Some(PaymentStatus::Succeeded as i32)
            {
                return Ok::<_, lnd_grpc_rust::LndClientError>(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;

    let return_inv = ctx
        .wallet1_lnd
        .lightning()
        .add_invoice(Invoice {
            value: 5_000,
            memo: "usability probe return".to_string(),
            private: true,
            ..Default::default()
        })
        .await?
        .into_inner()
        .payment_request;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if send_payment(ctx.dunder_lnd.clone(), return_inv.clone(), 1, 0).await?
                == Some(PaymentStatus::Succeeded as i32)
            {
                return Ok::<_, lnd_grpc_rust::LndClientError>(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;

    // Bad case: `/claim` after open returns owed: null; restart opens no second channel
    // and leaves Dunder's on-chain balance unchanged.
    let claim1 = post_claim(&ctx.http, &base_url, &mut ctx.wallet1_lnd, &ctx.wallet1_pub).await?;
    assert!(claim1["owed"].is_null());

    let onchain_before_restart = total_onchain_balance_sat(&mut ctx.dunder_lnd).await?;
    app.shutdown().await?;
    app = App::start_with_timings(ctx.config.clone(), ctx.timings, fast_payment_timings()).await?;
    let restarted_url = format!("http://{}", app.listen_addr());
    tokio::time::sleep(NO_OPEN_WATCH).await;

    let claim1_after = post_claim(
        &ctx.http,
        &restarted_url,
        &mut ctx.wallet1_lnd,
        &ctx.wallet1_pub,
    )
    .await?;
    assert!(claim1_after["owed"].is_null());
    assert_eq!(
        list_channels_with_peer(&mut ctx.dunder_lnd, &ctx.wallet1_pub)
            .await?
            .len(),
        1
    );
    assert_eq!(
        total_onchain_balance_sat(&mut ctx.dunder_lnd).await?,
        onchain_before_restart
    );

    w1_acceptor.stop().await;
    eprintln!("scenario 1 done in {:?}", started.elapsed());
    Ok(app)
}

async fn scenario_2_mpp_product_b_and_unpaid_cancelled_claim(
    ctx: &mut TestCtx,
    app: &AppHandle,
) -> DynResult<()> {
    let started = Instant::now();
    let base_url = format!("http://{}", app.listen_addr());
    let w2_acceptor =
        AutoChannelAcceptor::start(ctx.wallet2_lnd.clone(), AcceptAction::Accept).await?;
    let w3_acceptor =
        AutoChannelAcceptor::start(ctx.wallet3_lnd.clone(), AcceptAction::Accept).await?;

    // 2a. Product A, multi-part payment (150k sat split across shards <= 60k sat).
    let reg2 = register_receive(
        &ctx.http,
        &base_url,
        &mut ctx.wallet2_lnd,
        &ctx.wallet2_pub,
        150_000,
        "scenario 2 mpp",
    )
    .await?;
    let reg2_payreq = json_str(&reg2, "paymentRequest")?;
    let reg2_hash = json_str(&reg2, "paymentHash")?;

    let pay2 = send_payment(ctx.payer_lnd.clone(), reg2_payreq, 4, 60_000_000).await?;
    assert_eq!(pay2, Some(PaymentStatus::Succeeded as i32));

    let (req2_id, cp2, attempt2_id) =
        wait_for_request_opened(app, &reg2_hash, Duration::from_secs(20)).await?;
    let req2_htlcs = app.db().list_request_htlcs(req2_id).await?;
    assert!(
        req2_htlcs.len() >= 2,
        "expected multi-part payment (>= 2 HTLCs), got {}",
        req2_htlcs.len()
    );
    assert!(
        req2_htlcs
            .iter()
            .all(|h| h.resolution == HtlcResolution::Settled)
    );
    let w2_chans = wait_for_channel_count(&mut ctx.dunder_lnd, &ctx.wallet2_pub, 1).await?;
    assert_eq!(w2_chans.len(), 1);
    assert_eq!(w2_chans[0].channel_point, cp2);
    assert_eq!(w2_chans[0].capacity, 210_000);
    assert_eq!(w2_chans[0].remote_balance, 150_000);
    assert_eq!(w2_chans[0].memo, attempt_memo(&attempt2_id));

    // 2b. Product B (purchase 100k sat channel, push = 0).
    let pur_body = sign_wallet_request(
        &mut ctx.wallet3_lnd,
        &ctx.wallet3_pub,
        "/api/v1/purchase",
        json!({ "capacitySat": 100_000 }),
    )
    .await?;
    let pur_resp = ctx
        .http
        .post(format!("{base_url}/api/v1/purchase"))
        .json(&pur_body)
        .send()
        .await?;
    assert_eq!(pur_resp.status(), 200);
    let pur_json: Value = pur_resp.json().await?;
    assert_eq!(pur_json["capacitySat"], 100_000);
    assert_eq!(pur_json["pushSat"], 0);
    assert_eq!(pur_json["feeSat"], 1_500);
    let pur_payreq = json_str(&pur_json, "paymentRequest")?;
    let pur_hash = json_str(&pur_json, "paymentHash")?;

    let pay_pur = send_payment(ctx.payer_lnd.clone(), pur_payreq, 1, 0).await?;
    assert_eq!(pay_pur, Some(PaymentStatus::Succeeded as i32));

    let (_req_b_id, cp_b, attempt_b_id) =
        wait_for_request_opened(app, &pur_hash, Duration::from_secs(20)).await?;
    let w3_chans = wait_for_channel_count(&mut ctx.dunder_lnd, &ctx.wallet3_pub, 1).await?;
    assert_eq!(w3_chans.len(), 1);
    assert_eq!(w3_chans[0].channel_point, cp_b);
    assert_eq!(w3_chans[0].capacity, 100_000);
    assert_eq!(w3_chans[0].remote_balance, 0);
    assert_eq!(w3_chans[0].memo, attempt_memo(&attempt_b_id));

    // 2c. Bad case: unpaid and cancelled requests call `/claim` -> owed: null, no channel.
    let _unpaid = register_receive(
        &ctx.http,
        &base_url,
        &mut ctx.wallet4_lnd,
        &ctx.wallet4_pub,
        50_000,
        "unpaid",
    )
    .await?;
    let claim_unpaid =
        post_claim(&ctx.http, &base_url, &mut ctx.wallet4_lnd, &ctx.wallet4_pub).await?;
    assert!(claim_unpaid["owed"].is_null());

    let will_cancel = register_receive(
        &ctx.http,
        &base_url,
        &mut ctx.wallet4_lnd,
        &ctx.wallet4_pub,
        50_000,
        "cancelled",
    )
    .await?;
    let cancel_payreq = json_str(&will_cancel, "paymentRequest")?;
    let cancel_hash = json_str(&will_cancel, "paymentHash")?;

    ctx.dunder_lnd
        .lightning()
        .disconnect_peer(DisconnectPeerRequest {
            pub_key: ctx.wallet4_pub.clone(),
        })
        .await?;
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let peers = ctx
                .dunder_lnd
                .lightning()
                .list_peers(ListPeersRequest { latest_error: true })
                .await?
                .into_inner()
                .peers;
            if !peers.iter().any(|p| p.pub_key == ctx.wallet4_pub) {
                return Ok::<_, lnd_grpc_rust::LndClientError>(());
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;

    let cancel_pay = send_payment(ctx.payer_lnd.clone(), cancel_payreq, 1, 0).await?;
    assert_eq!(cancel_pay, Some(PaymentStatus::Failed as i32));
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let h = cancel_hash.clone();
            let st: String = app
                .db()
                .call(move |conn| {
                    Ok(conn.query_row(
                        "SELECT state FROM channel_request WHERE payment_hash = ?1",
                        [h],
                        |row| row.get(0),
                    )?)
                })
                .await?;
            if st == "cancelled" {
                return Ok::<_, dunder::db::DbError>(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await??;

    ctx.cluster.connect_peer("wallet4", "dunder").await?;
    let claim_cancelled =
        post_claim(&ctx.http, &base_url, &mut ctx.wallet4_lnd, &ctx.wallet4_pub).await?;
    assert!(claim_cancelled["owed"].is_null());
    assert!(
        list_channels_with_peer(&mut ctx.dunder_lnd, &ctx.wallet4_pub)
            .await?
            .is_empty()
    );

    w2_acceptor.stop().await;
    w3_acceptor.stop().await;
    eprintln!("scenario 2 done in {:?}", started.elapsed());
    Ok(())
}

async fn scenario_3_wallet_rejects_backoff_then_accepts(
    ctx: &mut TestCtx,
    app: &AppHandle,
) -> DynResult<()> {
    let started = Instant::now();
    let base_url = format!("http://{}", app.listen_addr());
    let w4_acceptor = AutoChannelAcceptor::start(
        ctx.wallet4_lnd.clone(),
        AcceptAction::Reject("wallet rejected channel".to_string()),
    )
    .await?;

    let onchain_before_s3 = total_onchain_balance_sat(&mut ctx.dunder_lnd).await?;
    let reg3 = register_receive(
        &ctx.http,
        &base_url,
        &mut ctx.wallet4_lnd,
        &ctx.wallet4_pub,
        40_000,
        "scenario 3 reject then accept",
    )
    .await?;
    let reg3_payreq = json_str(&reg3, "paymentRequest")?;
    let reg3_hash = json_str(&reg3, "paymentHash")?;

    let pay3 = send_payment(ctx.payer_lnd.clone(), reg3_payreq, 1, 0).await?;
    assert_eq!(pay3, Some(PaymentStatus::Succeeded as i32));

    let req3_id: i64 = app
        .db()
        .call({
            let h = reg3_hash.clone();
            move |conn| {
                Ok(conn.query_row(
                    "SELECT id FROM channel_request WHERE payment_hash = ?1",
                    [h],
                    |row| row.get(0),
                )?)
            }
        })
        .await?;

    let first_attempt_id = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let found: Option<(String, String, Option<String>)> = app
                .db()
                .call(move |conn| {
                    Ok(conn
                        .query_row(
                            "SELECT id, state, failure_kind FROM channel_open_attempt WHERE request_id = ?1 LIMIT 1",
                            [req3_id],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                        )
                        .ok())
                })
                .await?;
            if let Some((id, state, fk)) = found
                && (state == "unknown" || state == "cancelled")
            {
                assert_eq!(fk.as_deref(), Some("rejected"));
                return Ok::<_, dunder::db::DbError>(id);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;

    // Wait for `unknown -> cancelled` after the shortened 2s rejected release delay.
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let aid = first_attempt_id.clone();
            let st: String = app
                .db()
                .call(move |conn| {
                    Ok(conn.query_row(
                        "SELECT state FROM channel_open_attempt WHERE id = ?1",
                        [aid],
                        |row| row.get(0),
                    )?)
                })
                .await?;
            if st == "cancelled" {
                return Ok::<_, dunder::db::DbError>(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await??;

    // Dunder released the attempt only after making its node drop the wallet's connection
    // (lnd cancels a peer's funding flows when the connection ends): the wallet is gone
    // from the peer list.
    let peers_after_release = ctx
        .dunder_lnd
        .lightning()
        .list_peers(ListPeersRequest::default())
        .await?
        .into_inner()
        .peers;
    assert!(
        peers_after_release
            .iter()
            .all(|peer| peer.pub_key != ctx.wallet4_pub),
        "an attempt must not be released while its wallet is still connected"
    );

    // From here on the wallet accepts. The switch and `/claim` come before the wallet
    // reconnects: the worker opens nothing for a wallet that is not connected, so no retry
    // can meet the rejecting acceptor, and `/claim` is asked while the backoff has its whole
    // length left.
    w4_acceptor.set_action(AcceptAction::Accept);

    // `/claim` reports `retryAfter` with a future `retryAtUnix`.
    let claim_backoff =
        post_claim(&ctx.http, &base_url, &mut ctx.wallet4_lnd, &ctx.wallet4_pub).await?;
    let owed_backoff = &claim_backoff["owed"];
    assert_eq!(owed_backoff["requestId"], req3_id);
    assert_eq!(owed_backoff["status"], "retryAfter");
    let retry_at = owed_backoff["retryAtUnix"]
        .as_i64()
        .ok_or("missing retryAtUnix")?;
    assert!(retry_at > dunder::time::unix_now_secs());

    // A real wallet reconnects by itself; here the test does it. The backoff must hold off
    // the retry: the request gets exactly one more attempt, and that attempt is not created
    // before `retryAtUnix`. This is judged from the stored creation time, so a slow step in
    // this test can neither make a correct retry look early nor let an early one pass.
    ctx.cluster.connect_peer("wallet4", "dunder").await?;
    let connected_at = dunder::time::unix_now_secs();

    // The check below proves the backoff only if nothing else held the worker off: the
    // wallet must be Dunder's peer again (guard 2) while more than a second of the backoff
    // is left, which is twenty worker passes. A test run too slow for that fails here; it
    // does not pass without having tested the backoff. The time counted is the moment the
    // wallet's lnd reported the connection as made (both sides have the peer then); that
    // Dunder's node lists it is confirmed below, however long that answer takes.
    assert!(
        retry_at >= connected_at + 2,
        "the wallet was back online too late to test the backoff \
         (connected at {connected_at}, retryAtUnix {retry_at})"
    );
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let peers = ctx
                .dunder_lnd
                .lightning()
                .list_peers(ListPeersRequest::default())
                .await?
                .into_inner()
                .peers;
            if peers.iter().any(|peer| peer.pub_key == ctx.wallet4_pub) {
                return DynResult::Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;
    let (_, cp3, attempt3_id) =
        wait_for_request_opened(app, &reg3_hash, Duration::from_secs(15)).await?;
    assert_ne!(attempt3_id, first_attempt_id);
    let attempts_created_at: Vec<(String, i64)> = app
        .db()
        .call(move |conn| {
            let mut stmt = conn
                .prepare("SELECT id, created_at FROM channel_open_attempt WHERE request_id = ?1")?;
            let rows = stmt
                .query_map([req3_id], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<Result<Vec<_>, _>>()?;
            Ok(rows)
        })
        .await?;
    assert_eq!(
        attempts_created_at.len(),
        2,
        "the request must get exactly one retry: {attempts_created_at:?}"
    );
    let retry_created_at = attempts_created_at
        .iter()
        .find(|(id, _)| *id == attempt3_id)
        .map(|(_, created_at)| *created_at)
        .ok_or("missing the retry's attempt row")?;
    assert!(
        retry_created_at >= retry_at,
        "backoff must prevent creating a second attempt before retryAtUnix \
         (created at {retry_created_at}, retryAtUnix {retry_at})"
    );

    let w4_chans = wait_for_channel_count(&mut ctx.dunder_lnd, &ctx.wallet4_pub, 1).await?;
    assert_eq!(w4_chans.len(), 1);
    assert_eq!(w4_chans[0].channel_point, cp3);
    assert_eq!(w4_chans[0].capacity, 210_000);
    assert_eq!(w4_chans[0].remote_balance, 40_000);
    assert_eq!(w4_chans[0].memo, attempt_memo(&attempt3_id));

    let onchain_after_s3 = total_onchain_balance_sat(&mut ctx.dunder_lnd).await?;
    let s3_drop = onchain_before_s3 - onchain_after_s3;
    assert!(
        s3_drop >= 210_000 && s3_drop <= 210_000 + ctx.config.on_chain_fee.max_fee_sat as i64,
        "Dunder's balance must drop once by one channel + fee, dropped by {s3_drop}"
    );

    w4_acceptor.stop().await;
    eprintln!("scenario 3 done in {:?}", started.elapsed());
    Ok(())
}

async fn scenario_4a_stop_mid_open_then_accept(
    ctx: &mut TestCtx,
    mut app: AppHandle,
) -> DynResult<AppHandle> {
    let started = Instant::now();
    let base_url = format!("http://{}", app.listen_addr());
    let mut w3_manual = ManualChannelAcceptor::start(ctx.wallet3_lnd.clone()).await?;

    let reg4a = register_receive(
        &ctx.http,
        &base_url,
        &mut ctx.wallet3_lnd,
        &ctx.wallet3_pub,
        30_000,
        "scenario 4a mid-open accept",
    )
    .await?;
    let reg4a_payreq = json_str(&reg4a, "paymentRequest")?;
    let reg4a_hash = json_str(&reg4a, "paymentHash")?;

    let pay4a = send_payment(ctx.payer_lnd.clone(), reg4a_payreq, 1, 0).await?;
    assert_eq!(pay4a, Some(PaymentStatus::Succeeded as i32));

    let held_4a = tokio::time::timeout(Duration::from_secs(15), w3_manual.next_request())
        .await?
        .ok_or("missing held channel request 4a")?;

    let (req4a_id, sent_4a_id): (i64, String) = app
        .db()
        .call({
            let h = reg4a_hash.clone();
            move |conn| {
                let req_id: i64 = conn.query_row(
                    "SELECT id FROM channel_request WHERE payment_hash = ?1",
                    [h],
                    |row| row.get(0),
                )?;
                let (aid, st): (String, String) = conn.query_row(
                    "SELECT id, state FROM channel_open_attempt WHERE request_id = ?1",
                    [req_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                assert_eq!(st, "sent");
                Ok((req_id, aid))
            }
        })
        .await?;

    // Stop Dunder while wallet3 is STILL holding the funding handshake.
    app.shutdown().await?;
    {
        let check_db = Db::open(&ctx.config.database_path).await?;
        let aid = sent_4a_id.clone();
        let st: String = check_db
            .call(move |conn| {
                Ok(conn.query_row(
                    "SELECT state FROM channel_open_attempt WHERE id = ?1",
                    [aid],
                    |row| row.get(0),
                )?)
            })
            .await?;
        assert_eq!(st, "sent");
        check_db.close().await;
    }

    // Wallet3 accepts while Dunder is down: lnd completes the open with our memo.
    w3_manual
        .respond(&held_4a, AcceptAction::Accept)
        .await
        .map_err(|e| e.to_string())?;

    let expected_4a_memo = attempt_memo(&sent_4a_id);
    let observed_4a_cp = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let chans = list_channels_with_peer(&mut ctx.dunder_lnd, &ctx.wallet3_pub).await?;
            if let Some(ch) = chans.into_iter().find(|c| c.memo == expected_4a_memo) {
                return Ok::<_, lnd_grpc_rust::LndClientError>(ch.channel_point);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await??;

    // Restart Dunder: startup reconcile moves `sent -> unknown (ambiguous)`, immediately
    // matches the channel by memo, and finalizes WITHOUT opening a second channel.
    app = App::start_with_timings(ctx.config.clone(), ctx.timings, fast_payment_timings()).await?;
    let (_, cp4a, attempt4a_id) =
        wait_for_request_opened(&app, &reg4a_hash, Duration::from_secs(15)).await?;
    assert_eq!(attempt4a_id, sent_4a_id);
    assert_eq!(cp4a, observed_4a_cp);

    let count_4a_attempts: i64 = app
        .db()
        .call(move |conn| {
            Ok(conn.query_row(
                "SELECT COUNT(*) FROM channel_open_attempt WHERE request_id = ?1",
                [req4a_id],
                |row| row.get(0),
            )?)
        })
        .await?;
    assert_eq!(count_4a_attempts, 1);
    assert_eq!(
        list_channels_with_peer(&mut ctx.dunder_lnd, &ctx.wallet3_pub)
            .await?
            .len(),
        2
    );

    w3_manual.stop().await;
    eprintln!("scenario 4a done in {:?}", started.elapsed());
    Ok(app)
}

async fn scenario_4b_stop_mid_open_then_reject(
    ctx: &mut TestCtx,
    mut app: AppHandle,
) -> DynResult<AppHandle> {
    let started = Instant::now();
    let base_url = format!("http://{}", app.listen_addr());
    let mut w2_manual = ManualChannelAcceptor::start(ctx.wallet2_lnd.clone()).await?;

    let reg4b = register_receive(
        &ctx.http,
        &base_url,
        &mut ctx.wallet2_lnd,
        &ctx.wallet2_pub,
        30_000,
        "scenario 4b mid-open reject",
    )
    .await?;
    let reg4b_payreq = json_str(&reg4b, "paymentRequest")?;
    let reg4b_hash = json_str(&reg4b, "paymentHash")?;

    let pay4b = send_payment(ctx.payer_lnd.clone(), reg4b_payreq, 1, 0).await?;
    assert_eq!(pay4b, Some(PaymentStatus::Succeeded as i32));

    let held_4b = tokio::time::timeout(Duration::from_secs(15), w2_manual.next_request())
        .await?
        .ok_or("missing held channel request 4b")?;

    let (req4b_id, sent_4b_id): (i64, String) = app
        .db()
        .call({
            let h = reg4b_hash.clone();
            move |conn| {
                let req_id: i64 = conn.query_row(
                    "SELECT id FROM channel_request WHERE payment_hash = ?1",
                    [h],
                    |row| row.get(0),
                )?;
                let (aid, st): (String, String) = conn.query_row(
                    "SELECT id, state FROM channel_open_attempt WHERE request_id = ?1",
                    [req_id],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                assert_eq!(st, "sent");
                Ok((req_id, aid))
            }
        })
        .await?;

    // Stop Dunder, then reject the held request, then allow future opens.
    app.shutdown().await?;
    w2_manual
        .respond(
            &held_4b,
            AcceptAction::Reject("rejected while dunder stopped".to_string()),
        )
        .await
        .map_err(|e| e.to_string())?;
    w2_manual.stop().await;
    let w2_auto = AutoChannelAcceptor::start(ctx.wallet2_lnd.clone(), AcceptAction::Accept).await?;

    // Restart Dunder: `sent -> unknown (ambiguous)` -> after the shortened 2s ambiguous
    // delay Dunder has its node disconnect the wallet, sees it gone, and releases the
    // attempt (clean non-empty baseline) -> backoff -> retry opens 1 channel.
    app = App::start_with_timings(ctx.config.clone(), ctx.timings, fast_payment_timings()).await?;
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let aid = sent_4b_id.clone();
            let st: String = app
                .db()
                .call(move |conn| {
                    Ok(conn.query_row(
                        "SELECT state FROM channel_open_attempt WHERE id = ?1",
                        [aid],
                        |row| row.get(0),
                    )?)
                })
                .await?;
            if st == "cancelled" {
                return Ok::<_, dunder::db::DbError>(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await??;
    // The wallet comes back, as a real one does by itself.
    ctx.cluster.connect_peer("wallet2", "dunder").await?;
    let (_, _cp4b, attempt4b_id) =
        wait_for_request_opened(&app, &reg4b_hash, Duration::from_secs(20)).await?;
    assert_ne!(attempt4b_id, sent_4b_id);

    let attempts_4b: Vec<(String, OpenAttemptState, Option<FailureKind>)> = app
        .db()
        .call(move |conn| {
            let mut stmt = conn.prepare(
                "SELECT id, state, failure_kind FROM channel_open_attempt
                 WHERE request_id = ?1 ORDER BY created_at ASC, id ASC",
            )?;
            let rows = stmt.query_map([req4b_id], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                ))
            })?;
            let mut out = Vec::new();
            for r in rows {
                let (id, st, fk) = r?;
                let parsed_st = OpenAttemptState::parse(&st)
                    .ok_or_else(|| dunder::db::DbError::CorruptData(st.clone()))?;
                let parsed_fk = fk
                    .as_deref()
                    .map(|s| {
                        FailureKind::parse(s)
                            .ok_or_else(|| dunder::db::DbError::CorruptData(s.to_string()))
                    })
                    .transpose()?;
                out.push((id, parsed_st, parsed_fk));
            }
            Ok(out)
        })
        .await?;
    assert_eq!(attempts_4b.len(), 2);
    let first_4b = attempts_4b
        .iter()
        .find(|(id, _, _)| *id == sent_4b_id)
        .ok_or("original attempt missing")?;
    assert_eq!(first_4b.1, OpenAttemptState::Cancelled);
    assert_eq!(first_4b.2, Some(FailureKind::Ambiguous));

    assert_eq!(
        wait_for_channel_count(&mut ctx.dunder_lnd, &ctx.wallet2_pub, 2)
            .await?
            .len(),
        2
    );

    w2_auto.stop().await;
    eprintln!("scenario 4b done in {:?}", started.elapsed());
    Ok(app)
}

async fn verify_global_financial_invariants(
    ctx: &mut TestCtx,
    app: &AppHandle,
    initial_total_sat: i64,
) -> DynResult<()> {
    let wallet_pubs = [
        ctx.wallet1_pub.as_str(),
        ctx.wallet2_pub.as_str(),
        ctx.wallet3_pub.as_str(),
        ctx.wallet4_pub.as_str(),
    ];
    let all_dunder_chans = ctx
        .dunder_lnd
        .lightning()
        .list_channels(ListChannelsRequest {
            active_only: false,
            ..Default::default()
        })
        .await?
        .into_inner()
        .channels;
    let pending = ctx
        .dunder_lnd
        .lightning()
        .pending_channels(PendingChannelsRequest {
            include_raw_tx: false,
        })
        .await?
        .into_inner();
    assert!(
        pending.pending_open_channels.is_empty(),
        "all zero-conf test channels should be active, not pending"
    );

    let wallet_chans: HashMap<String, &Channel> = all_dunder_chans
        .iter()
        .filter(|c| wallet_pubs.contains(&c.remote_pubkey.as_str()))
        .map(|c| (c.channel_point.clone(), c))
        .collect();

    let opened_rows: Vec<(i64, String, i64, i64, i64, i64)> = app
        .db()
        .call(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id, channel_point, invoice_amount_msat, amount_paid_msat, capacity_sat, push_sat
                 FROM channel_request
                 WHERE state = 'opened'",
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })?;
            let mut out = Vec::new();
            for r in rows {
                out.push(r?);
            }
            Ok(out)
        })
        .await?;

    assert_eq!(wallet_chans.len(), opened_rows.len());
    assert_eq!(opened_rows.len(), 6);

    let mut total_paid_sat: i64 = 0;
    let mut total_pushed_sat: i64 = 0;
    for (req_id, cp, inv_msat, paid_msat, cap_sat, push_sat) in &opened_rows {
        let ch = wallet_chans
            .get(cp)
            .ok_or("opened request channel_point missing on lnd")?;
        assert_eq!(ch.capacity, *cap_sat);
        assert_eq!(ch.remote_balance, *push_sat);
        assert!(*paid_msat >= *inv_msat);
        let htlcs = app.db().list_request_htlcs(*req_id).await?;
        assert!(!htlcs.is_empty());
        assert!(
            htlcs
                .iter()
                .all(|h| h.resolution == HtlcResolution::Settled)
        );
        let sum_msat: i64 = htlcs.iter().map(|h| h.amount_msat).sum();
        assert!(sum_msat >= *inv_msat);
        total_paid_sat += paid_msat / 1_000;
        total_pushed_sat += *push_sat;
    }

    let final_onchain = total_onchain_balance_sat(&mut ctx.dunder_lnd).await?;
    let (final_chan_local, final_chan_commit) =
        total_all_channels_local_and_commit_sat(&mut ctx.dunder_lnd).await?;
    let final_total_sat = final_onchain + final_chan_local + final_chan_commit;

    let expected_before_funding_fees = initial_total_sat + total_paid_sat - total_pushed_sat;
    let implied_funding_fees = expected_before_funding_fees - final_total_sat;
    assert!(
        implied_funding_fees > 0
            && implied_funding_fees
                <= (opened_rows.len() as i64) * (ctx.config.on_chain_fee.max_fee_sat as i64),
        "unexpected balance drift: initial={initial_total_sat} paid={total_paid_sat} pushed={total_pushed_sat} final={final_total_sat} implied_funding_fees={implied_funding_fees}"
    );
    eprintln!(
        "financial invariant verified: opened={}, implied_funding_fees={} sat",
        opened_rows.len(),
        implied_funding_fees
    );
    Ok(())
}

struct TwoHopForward<'a> {
    dunder_pub: &'a str,
    recipient_pub: &'a str,
    in_chan_id: u64,
    out_chan_id: u64,
    amount_sat: i64,
    block_height: u32,
}

/// Builds a two-hop `payer -> dunder -> recipient` route by hand (explicit hop pubkeys,
/// so no gossip sync is needed) and sends a payment to `recipient_lnd`'s fresh invoice via
/// `SendToRouteV2`.
async fn send_two_hop_forward(
    payer_lnd: &mut LndClient,
    recipient_lnd: &mut LndClient,
    params: TwoHopForward<'_>,
) -> DynResult<lnd_grpc_rust::lnrpc::HtlcAttempt> {
    let inv = recipient_lnd
        .lightning()
        .add_invoice(Invoice {
            value: params.amount_sat,
            cltv_expiry: 40,
            memo: "node policy forward test".to_string(),
            ..Default::default()
        })
        .await?
        .into_inner();

    let amt_msat = params.amount_sat * 1_000;
    let fee_msat = 5_000i64;
    let final_expiry = params.block_height + 60;
    let total_time_lock = final_expiry + 100;

    let route = Route {
        total_time_lock,
        total_amt_msat: amt_msat + fee_msat,
        total_fees_msat: fee_msat,
        hops: vec![
            Hop {
                chan_id: params.in_chan_id,
                pub_key: params.dunder_pub.to_string(),
                amt_to_forward_msat: amt_msat,
                fee_msat,
                expiry: final_expiry,
                ..Default::default()
            },
            Hop {
                chan_id: params.out_chan_id,
                pub_key: params.recipient_pub.to_string(),
                amt_to_forward_msat: amt_msat,
                fee_msat: 0,
                expiry: final_expiry,
                mpp_record: Some(MppRecord {
                    payment_addr: inv.payment_addr,
                    total_amt_msat: amt_msat,
                }),
                ..Default::default()
            },
        ],
        ..Default::default()
    };

    let attempt = payer_lnd
        .router()
        .send_to_route_v2(SendToRouteRequest {
            payment_hash: inv.r_hash,
            route: Some(route),
            ..Default::default()
        })
        .await?
        .into_inner();
    Ok(attempt)
}

/// Scenario 5 (M5 node policy):
/// - Good case: a forward from `payer`'s public channel through Dunder to `wallet2`'s
///   private zero-conf channel (addressed by its alias SCID) succeeds with policy on.
/// - Bad case: open a new public channel `dunder -> router` after the channel map is
///   cached; a forward from `payer`'s public channel through Dunder to that public
///   channel fails at Dunder with `TEMPORARY_CHANNEL_FAILURE` (after a cache-miss reload),
///   and Dunder's balances do not change. `router` has no private channel with Dunder:
///   a peer that has one is treated as a wallet and its public channels are not refused
///   (lnd may carry the forward over any channel with that peer), so the wallets of the
///   earlier scenarios cannot be used here.
/// - Control: restart Dunder with `nodePolicy.rejectPublicToPublicForwards = false`; the
///   same public-to-public forward now succeeds, proving the interceptor caused the failure.
async fn scenario_5_node_policy_forwards(
    ctx: &mut TestCtx,
    app: AppHandle,
) -> DynResult<AppHandle> {
    assert!(
        ctx.config.node_policy.reject_public_to_public_forwards,
        "shared e2e config must run with node policy enabled"
    );

    let dunder_pub = app.node_info().identity_pubkey.clone();
    let block_height = app.lnd().block_height().await?;

    // Pick a confirmed public channel payer -> dunder with enough outbound balance.
    let pub_in_chan = list_channels_with_peer(&mut ctx.payer_lnd, &dunder_pub)
        .await?
        .into_iter()
        .find(|ch| !ch.private && ch.active && ch.local_balance >= 50_000)
        .ok_or("no active public payer -> dunder channel with sufficient local balance")?;

    // Good case: forward public -> private zero-conf channel (named by alias SCID).
    let wallet2_priv_chan = list_channels_with_peer(&mut ctx.dunder_lnd, &ctx.wallet2_pub)
        .await?
        .into_iter()
        .find(|ch| ch.private && ch.active && ch.local_balance >= 20_000)
        .ok_or("no active private dunder -> wallet2 channel with sufficient local balance")?;
    let wallet2_out_id = wallet2_priv_chan
        .alias_scids
        .first()
        .copied()
        .filter(|&id| id != 0)
        .unwrap_or(wallet2_priv_chan.chan_id);

    let priv_attempt = send_two_hop_forward(
        &mut ctx.payer_lnd,
        &mut ctx.wallet2_lnd,
        TwoHopForward {
            dunder_pub: &dunder_pub,
            recipient_pub: &ctx.wallet2_pub,
            in_chan_id: pub_in_chan.chan_id,
            out_chan_id: wallet2_out_id,
            amount_sat: 10_000,
            block_height,
        },
    )
    .await?;
    assert_eq!(
        priv_attempt.status,
        HtlcStatus::Succeeded as i32,
        "public-to-private forward (alias {wallet2_out_id}) must succeed with policy on: {priv_attempt:?}"
    );
    let after_priv_forward = Instant::now();

    // Bad case: open a fresh public channel dunder -> router (not yet in the 30s cache).
    ctx.cluster
        .open_channel_with_amount("dunder", "router", 100_000)
        .await?;

    // Wait past the 1s miss-reload cooldown so the first forward on the new public channel
    // is guaranteed to trigger the cache-miss reload rather than hitting the rate limit.
    let min_gap = Duration::from_millis(1_100);
    if let Some(remaining) = min_gap.checked_sub(after_priv_forward.elapsed()) {
        tokio::time::sleep(remaining).await;
    }

    let pub_out_chan = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let chans = list_channels_with_peer(&mut ctx.dunder_lnd, &ctx.router_pub).await?;
            if let Some(ch) = chans
                .into_iter()
                .find(|ch| !ch.private && ch.active && ch.local_balance >= 50_000)
            {
                return Ok::<_, lnd_grpc_rust::LndClientError>(ch);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await??;

    let block_height = app.lnd().block_height().await?;
    let onchain_before = total_onchain_balance_sat(&mut ctx.dunder_lnd).await?;
    let (chan_local_before, chan_commit_before) =
        total_all_channels_local_and_commit_sat(&mut ctx.dunder_lnd).await?;

    let rejected_attempt = send_two_hop_forward(
        &mut ctx.payer_lnd,
        &mut ctx.router_lnd,
        TwoHopForward {
            dunder_pub: &dunder_pub,
            recipient_pub: &ctx.router_pub,
            in_chan_id: pub_in_chan.chan_id,
            out_chan_id: pub_out_chan.chan_id,
            amount_sat: 10_000,
            block_height,
        },
    )
    .await?;
    assert_eq!(
        rejected_attempt.status,
        HtlcStatus::Failed as i32,
        "public-to-public forward must fail with policy on: {rejected_attempt:?}"
    );
    let failure = rejected_attempt
        .failure
        .as_ref()
        .ok_or("failed public-to-public forward missing failure details")?;
    assert_eq!(
        failure.code,
        FailureCode::TemporaryChannelFailure as i32,
        "expected TEMPORARY_CHANNEL_FAILURE from interceptor, got {failure:?}"
    );
    assert_eq!(
        failure.failure_source_index, 1,
        "failure must originate at Dunder (hop 1), got {failure:?}"
    );

    let onchain_after = total_onchain_balance_sat(&mut ctx.dunder_lnd).await?;
    let (chan_local_after, chan_commit_after) =
        total_all_channels_local_and_commit_sat(&mut ctx.dunder_lnd).await?;
    assert_eq!(onchain_after, onchain_before);
    assert_eq!(chan_local_after, chan_local_before);
    assert_eq!(chan_commit_after, chan_commit_before);

    // Control: restart Dunder with the policy off and send the exact same route.
    app.shutdown().await?;
    let mut off_config = ctx.config.clone();
    off_config.node_policy.reject_public_to_public_forwards = false;
    let app_off = Box::pin(App::start_with_timings(
        off_config,
        ctx.timings,
        fast_payment_timings(),
    ))
    .await?;

    let allowed_attempt = send_two_hop_forward(
        &mut ctx.payer_lnd,
        &mut ctx.router_lnd,
        TwoHopForward {
            dunder_pub: &dunder_pub,
            recipient_pub: &ctx.router_pub,
            in_chan_id: pub_in_chan.chan_id,
            out_chan_id: pub_out_chan.chan_id,
            amount_sat: 10_000,
            block_height,
        },
    )
    .await?;
    assert_eq!(
        allowed_attempt.status,
        HtlcStatus::Succeeded as i32,
        "same public-to-public forward must succeed when policy is off: {allowed_attempt:?}"
    );
    eprintln!(
        "scenario 5 (node policy): public->private (alias={}) succeeded, public->public ({}->{}) rejected at hop 1 then succeeded with policy off",
        wallet2_out_id, pub_in_chan.chan_id, pub_out_chan.chan_id
    );

    Ok(app_off)
}

async fn count_admin_actions(app: &AppHandle) -> DynResult<i64> {
    let count = app
        .db()
        .call(|conn| Ok(conn.query_row("SELECT COUNT(*) FROM admin_action", [], |r| r.get(0))?))
        .await?;
    Ok(count)
}

/// Stores a `settled` purchase request for `pubkey` with one attempt that was sent, became
/// `unknown` and was released (`cancelled`), through the states the triggers allow. All rows
/// carry the time `at`.
async fn seed_settled_request_with_released_attempt(
    app: &AppHandle,
    pubkey: &str,
    attempt_id: &str,
    seed: u8,
    capacity_sat: i64,
    baseline_open_json: String,
    at: i64,
) -> DynResult<i64> {
    let pk = pubkey.to_string();
    let aid = attempt_id.to_string();
    let req_id = app
        .db()
        .call(move |conn| {
            let preimage = Preimage::from_bytes([seed; 32]);
            let fee_msat: i64 = 5_000_000;
            let chan_id = 8_888_800 + u64::from(seed);
            let inserted = dunder::db::insert_channel_request_with_cap(
                conn,
                &NewChannelRequest {
                    kind: RequestKind::Purchase,
                    pubkey: pk.clone(),
                    payment_hash: preimage.payment_hash_hex(),
                    preimage,
                    invoice: Some(format!("lnbc1m6cseed{seed}")),
                    lnd_add_index: Some(888_800 + u64::from(seed)),
                    invoice_amount_msat: fee_msat,
                    fee_msat,
                    capacity_sat,
                    push_sat: 0,
                    created_at: at,
                    expires_at: at + 600,
                },
                &|| at,
                600,
                100,
                0,
            )?;
            let req_id = match inserted {
                InsertRequestOutcome::Inserted { id, .. } => id,
                other => {
                    return Err(dunder::db::DbError::CorruptData(format!(
                        "unexpected seed insert: {other:?}"
                    )));
                }
            };
            assert!(dunder::db::transition_request_state(
                conn,
                req_id,
                RequestState::Registered,
                RequestState::Settling,
                &TransitionDetails {
                    now: at,
                    ..Default::default()
                },
            )?);
            assert!(dunder::db::settle_request_with_htlcs(
                conn,
                req_id,
                &[NewRequestHtlc {
                    chan_id,
                    htlc_index: 1,
                    amount_msat: fee_msat,
                    expiry_height: 850_000,
                }],
                at,
            )?);
            dunder::db::apply_htlc_resolutions(
                conn,
                req_id,
                &[HtlcResolutionUpdate {
                    chan_id,
                    htlc_index: 1,
                    resolution: HtlcResolution::Settled,
                    offchain: true,
                }],
                at,
            )?;
            dunder::db::reserve_channel_open_attempt(
                conn,
                &NewChannelOpenAttempt {
                    id: aid.clone(),
                    request_id: req_id,
                    pubkey: pk,
                    capacity_sat,
                    push_sat: 0,
                    zero_conf: true,
                    taproot: true,
                    baseline_open_channel_points: baseline_open_json,
                    baseline_closed_channel_points: "[]".to_string(),
                    created_at: at,
                },
            )?;
            assert!(dunder::db::mark_open_attempt_sent(conn, &aid, at)?);
            assert!(dunder::db::mark_open_attempt_unknown(
                conn,
                &aid,
                FailureKind::Rejected,
                Some("synthetic rejected"),
                at,
            )?);
            assert!(dunder::db::cancel_open_attempt(
                conn,
                &aid,
                OpenAttemptState::Unknown,
                None,
                at,
            )?);
            Ok(req_id)
        })
        .await?;
    Ok(req_id)
}

/// Scenario 6 (M6c admin resolution):
/// - Good case (acknowledge channel): wallet4's acceptor rejects Dunder's open so the
///   attempt enters `unknown`, and wallet4 opens an unrelated channel to Dunder. The worker
///   does not release the attempt; `GET /admin/api/open-attempts/<id>` shows the channel as
///   `unexplained`; after the admin acknowledges it, the worker releases the attempt by its
///   own rules and opens exactly one channel for the request on a new attempt.
/// - Bad cases (each writes nothing): acknowledging without a session (401), marking opened
///   with a baseline channel (409), acknowledging a channel that carries the attempt's memo
///   (409), and `cancel-settling` when lnd still has the invoice (409).
/// - Guard 4: a `settled` request with a released attempt is not opened again while a
///   channel with the wallet is unexplained for that attempt (bad case); after the admin
///   acknowledges the channel, the worker opens exactly one channel (good case).
/// - Good cases (mark opened & cancel-settling): marking a sent-then-cancelled attempt
///   opened with its late channel (the one carrying its memo) moves attempt and request to
///   `opened` and the worker opens nothing more; `cancel-settling` cancels a `settling`
///   request whose payment hash lnd does not have.
async fn scenario_6_admin_resolution(ctx: &mut TestCtx, app: &AppHandle) -> DynResult<()> {
    let started = Instant::now();
    let base_url = format!("http://{}", app.listen_addr());
    let origin = "https://dunder.test";

    // Seed an admin and active session directly so we exercise the HTTP admin API cleanly.
    let admin_pk = format!("02{}", "e".repeat(64));
    let session_token = dunder::random::random_hex::<32>()?;
    let token_hash = hash_session_token(&session_token);
    let cookie = format!("__Host-dunder_session={session_token}");
    {
        let pk = admin_pk.clone();
        let th = token_hash.clone();
        let now = dunder::time::unix_now_secs();
        app.db()
            .call(move |conn| {
                dunder::db::insert_admin(conn, &pk, "M6c Admin", now)?;
                let sess = dunder::db::create_admin_session(conn, &th, &pk, &|| now)?;
                assert!(sess.is_some());
                Ok(())
            })
            .await?;
    }

    // --- Part A: unexplained wallet channel -> stuck unknown -> acknowledge -> worker releases ---
    let w4_before = list_channels_with_peer(&mut ctx.dunder_lnd, &ctx.wallet4_pub).await?;
    assert_eq!(w4_before.len(), 1);
    let w4_baseline_cp = w4_before[0].channel_point.clone();

    let w4_acceptor = AutoChannelAcceptor::start(
        ctx.wallet4_lnd.clone(),
        AcceptAction::Reject("wallet4 rejects first open for m6c".to_string()),
    )
    .await?;

    let reg6 = register_receive(
        &ctx.http,
        &base_url,
        &mut ctx.wallet4_lnd,
        &ctx.wallet4_pub,
        30_000,
        "scenario 6 m6c ack",
    )
    .await?;
    let reg6_payreq = json_str(&reg6, "paymentRequest")?;
    let reg6_hash = json_str(&reg6, "paymentHash")?;

    let pay6 = send_payment(ctx.payer_lnd.clone(), reg6_payreq, 1, 0).await?;
    assert_eq!(pay6, Some(PaymentStatus::Succeeded as i32));

    let req6_id: i64 = app
        .db()
        .call({
            let h = reg6_hash.clone();
            move |conn| {
                Ok(conn.query_row(
                    "SELECT id FROM channel_request WHERE payment_hash = ?1",
                    [h],
                    |r| r.get(0),
                )?)
            }
        })
        .await?;

    let stuck_attempt_id = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let found: Option<(String, String, Option<String>)> = app
                .db()
                .call(move |conn| {
                    Ok(conn
                        .query_row(
                            "SELECT id, state, failure_kind FROM channel_open_attempt WHERE request_id = ?1 LIMIT 1",
                            [req6_id],
                            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                        )
                        .ok())
                })
                .await?;
            if let Some((id, state, fk)) = found
                && state == "unknown"
            {
                assert_eq!(fk.as_deref(), Some("rejected"));
                return Ok::<_, dunder::db::DbError>(id);
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await??;

    // Wallet4 opens a 50k sat channel to Dunder while the attempt is unresolved. The worker
    // cannot release the attempt before the rejected release delay has passed (see
    // `SCENARIO_6_REJECTED_RELEASE_DELAY_SECS`), which leaves this open time to show on
    // Dunder's node.
    ctx.cluster
        .open_channel_with_amount("wallet4", "dunder", 50_000)
        .await?;
    let w4_chans_after_self_open =
        wait_for_channel_count(&mut ctx.dunder_lnd, &ctx.wallet4_pub, 2).await?;
    let wallet4_opened_cp = w4_chans_after_self_open
        .iter()
        .find(|c| c.channel_point != w4_baseline_cp)
        .ok_or("missing wallet4-opened channel")?
        .channel_point
        .clone();

    // Wait past the rejected release delay and the offline settle, with a second to spare:
    // the worker MUST NOT release it.
    tokio::time::sleep(
        Duration::from_secs(ctx.timings.rejected_release_delay_secs)
            + ctx.timings.offline_settle
            + Duration::from_secs(1),
    )
    .await;
    let stuck_state: String = app
        .db()
        .call({
            let aid = stuck_attempt_id.clone();
            move |conn| {
                Ok(conn.query_row(
                    "SELECT state FROM channel_open_attempt WHERE id = ?1",
                    [aid],
                    |r| r.get(0),
                )?)
            }
        })
        .await?;
    assert_eq!(
        stuck_state, "unknown",
        "worker must not release an attempt while an unexplained wallet channel exists"
    );

    // Inspect via GET /admin/api/open-attempts/<id>.
    let detail_resp = ctx
        .http
        .get(format!(
            "{base_url}/admin/api/open-attempts/{stuck_attempt_id}"
        ))
        .header("x-forwarded-proto", "https")
        .header("sec-fetch-site", "same-origin")
        .header("cookie", &cookie)
        .send()
        .await?;
    assert_eq!(detail_resp.status(), 200);
    let detail: Value = detail_resp.json().await?;
    assert_eq!(detail["status"], "OK");
    assert_eq!(detail["requestId"], req6_id);
    assert_eq!(detail["requestState"], "settled");
    assert_eq!(detail["baselinesParse"], true);
    assert_eq!(detail["lndAvailable"], true);
    assert_eq!(detail["verdict"]["status"], "unexpectedOpenChannel");
    assert_eq!(detail["verdict"]["channelPoint"], wallet4_opened_cp);
    let channels = detail["channels"]
        .as_array()
        .ok_or("missing channels array")?;
    let unexplained_entry = channels
        .iter()
        .find(|c| c["channelPoint"].as_str() == Some(wallet4_opened_cp.as_str()))
        .ok_or("missing unexplained channel in read endpoint")?;
    assert_eq!(unexplained_entry["list"], "open");
    assert_eq!(unexplained_entry["capacitySat"], 50_000);
    assert_eq!(unexplained_entry["initiator"], "wallet");
    assert_eq!(unexplained_entry["judgement"], "unexplained");

    // Bad case 1: acknowledging without a session is refused (401) and writes nothing.
    let actions_before = count_admin_actions(app).await?;
    let unauth_ack = ctx
        .http
        .post(format!(
            "{base_url}/admin/api/open-attempts/{stuck_attempt_id}/acknowledge-channel"
        ))
        .header("x-forwarded-proto", "https")
        .header("origin", origin)
        .json(&json!({
            "channelPoint": wallet4_opened_cp,
            "note": "no session"
        }))
        .send()
        .await?;
    assert_eq!(unauth_ack.status(), 401);
    assert_eq!(count_admin_actions(app).await?, actions_before);

    // Bad case 2: marking an attempt opened with a baseline channel is refused (409) and writes nothing.
    let bad_mark_base = ctx
        .http
        .post(format!(
            "{base_url}/admin/api/open-attempts/{stuck_attempt_id}/mark-opened"
        ))
        .header("x-forwarded-proto", "https")
        .header("origin", origin)
        .header("cookie", &cookie)
        .header("dunder-acting-admin", &admin_pk)
        .json(&json!({
            "channelPoint": w4_baseline_cp,
            "note": "baseline channel"
        }))
        .send()
        .await?;
    assert_eq!(bad_mark_base.status(), 409);
    let bad_mark_base_json: Value = bad_mark_base.json().await?;
    assert_eq!(bad_mark_base_json["code"], "CHANNEL_IN_BASELINE");
    assert_eq!(count_admin_actions(app).await?, actions_before);

    // Good case: admin acknowledges the wallet-opened channel.
    let ack_resp = ctx
        .http
        .post(format!(
            "{base_url}/admin/api/open-attempts/{stuck_attempt_id}/acknowledge-channel"
        ))
        .header("x-forwarded-proto", "https")
        .header("origin", origin)
        .header("cookie", &cookie)
        .header("dunder-acting-admin", &admin_pk)
        .json(&json!({
            "channelPoint": wallet4_opened_cp,
            "note": "wallet4 opened this 50k channel itself"
        }))
        .send()
        .await?;
    assert_eq!(ack_resp.status(), 200);
    let ack_json: Value = ack_resp.json().await?;
    assert_eq!(ack_json["status"], "OK");
    assert_eq!(ack_json["changed"], true);
    assert_eq!(ack_json["action"]["action"], "acknowledge_channel");
    assert_eq!(ack_json["action"]["attemptId"], stuck_attempt_id);
    assert_eq!(ack_json["action"]["channelPoint"], wallet4_opened_cp);
    assert_eq!(count_admin_actions(app).await?, actions_before + 1);

    // Acknowledging the same channel a second time is 200 and writes nothing.
    let ack_again = ctx
        .http
        .post(format!(
            "{base_url}/admin/api/open-attempts/{stuck_attempt_id}/acknowledge-channel"
        ))
        .header("x-forwarded-proto", "https")
        .header("origin", origin)
        .header("cookie", &cookie)
        .header("dunder-acting-admin", &admin_pk)
        .json(&json!({
            "channelPoint": wallet4_opened_cp,
            "note": "duplicate ack"
        }))
        .send()
        .await?;
    assert_eq!(ack_again.status(), 200);
    let ack_again_json: Value = ack_again.json().await?;
    assert_eq!(ack_again_json["changed"], false);
    assert!(ack_again_json["action"].is_null());
    assert_eq!(count_admin_actions(app).await?, actions_before + 1);

    // Switch wallet4 acceptor to Accept; the worker now releases the stuck attempt by its
    // own rules (disconnecting wallet4 first), then opens a new channel on a new attempt.
    w4_acceptor.set_action(AcceptAction::Accept);
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let aid = stuck_attempt_id.clone();
            let st: String = app
                .db()
                .call(move |conn| {
                    Ok(conn.query_row(
                        "SELECT state FROM channel_open_attempt WHERE id = ?1",
                        [aid],
                        |r| r.get(0),
                    )?)
                })
                .await?;
            if st == "cancelled" {
                return Ok::<_, dunder::db::DbError>(());
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    })
    .await??;

    // Reconnect wallet4 (the worker disconnected it to confirm offline before releasing).
    ctx.cluster.connect_peer("wallet4", "dunder").await?;
    let (_, req6_cp, opened_attempt_id) =
        wait_for_request_opened(app, &reg6_hash, Duration::from_secs(20)).await?;
    assert_ne!(opened_attempt_id, stuck_attempt_id);

    let w4_chans_final = wait_for_channel_count(&mut ctx.dunder_lnd, &ctx.wallet4_pub, 3).await?;
    let opened_for_req6: Vec<&Channel> = w4_chans_final
        .iter()
        .filter(|c| c.channel_point != w4_baseline_cp && c.channel_point != wallet4_opened_cp)
        .collect();
    assert_eq!(opened_for_req6.len(), 1);
    assert_eq!(opened_for_req6[0].channel_point, req6_cp);
    assert_eq!(opened_for_req6[0].memo, attempt_memo(&opened_attempt_id));
    w4_acceptor.stop().await;

    // --- Part B: the channel of a released attempt turns up late ---
    // An attempt was sent, its result stayed unknown, and the worker released it. Then its
    // channel appears after all, carrying the attempt's memo. Acknowledging that channel as
    // unrelated must be refused (it would let the request be paid a second time); marking
    // the attempt opened with it closes the payout.
    let synth_attempt_id = "c0ffeec0ffeec0ffeec0ffeec0ffee01".to_string();
    let w1_before = list_channels_with_peer(&mut ctx.dunder_lnd, &ctx.wallet1_pub).await?;
    let w1_baseline_cps: Vec<String> = w1_before.iter().map(|c| c.channel_point.clone()).collect();
    let w1_baseline_json = serde_json::to_string(&w1_baseline_cps)?;

    // Dunder's lnd opens a 100k sat channel to wallet1 carrying the attempt's memo, as the
    // worker's own open call does. It is left unconfirmed: lnd lists it as pending-open
    // with its memo, which is all the checks need.
    ctx.cluster.connect_peer("dunder", "wallet1").await?;
    let late_cp = ctx
        .dunder_lnd
        .lightning()
        .open_channel_sync(OpenChannelRequest {
            node_pubkey: dunder::hex::decode(&ctx.wallet1_pub)?,
            local_funding_amount: 100_000,
            private: true,
            memo: attempt_memo(&synth_attempt_id),
            ..Default::default()
        })
        .await?
        .into_inner();
    let late_cp = dunder::channels::parse_channel_point(&late_cp)
        .ok_or("lnd returned no channel point for the late channel")?;
    assert!(!w1_baseline_cps.contains(&late_cp));

    // Create a settled purchase request (capacity 100k) and a sent-then-cancelled attempt
    // through the states the triggers allow, with the baseline taken before the channel
    // existed. The channel's memo makes the worker hold the request (guard 4).
    let synth_req_id = seed_settled_request_with_released_attempt(
        app,
        &ctx.wallet1_pub,
        &synth_attempt_id,
        0x61,
        100_000,
        w1_baseline_json.clone(),
        dunder::time::unix_now_secs(),
    )
    .await?;

    // Bad case 3: acknowledging the channel that carries the attempt's memo is refused (409)
    // and writes nothing.
    let actions_before_bad_ack = count_admin_actions(app).await?;
    let bad_ack_own = ctx
        .http
        .post(format!(
            "{base_url}/admin/api/open-attempts/{synth_attempt_id}/acknowledge-channel"
        ))
        .header("x-forwarded-proto", "https")
        .header("origin", origin)
        .header("cookie", &cookie)
        .header("dunder-acting-admin", &admin_pk)
        .json(&json!({
            "channelPoint": late_cp,
            "note": "trying to acknowledge the attempt's own channel"
        }))
        .send()
        .await?;
    assert_eq!(bad_ack_own.status(), 409);
    let bad_ack_own_json: Value = bad_ack_own.json().await?;
    assert_eq!(bad_ack_own_json["code"], "CHANNEL_CARRIES_ATTEMPT_MEMO");
    assert_eq!(count_admin_actions(app).await?, actions_before_bad_ack);

    // Good case (mark opened): the admin marks the released attempt opened with its late
    // channel; attempt and request move to `opened`.
    let mark_resp = ctx
        .http
        .post(format!(
            "{base_url}/admin/api/open-attempts/{synth_attempt_id}/mark-opened"
        ))
        .header("x-forwarded-proto", "https")
        .header("origin", origin)
        .header("cookie", &cookie)
        .header("dunder-acting-admin", &admin_pk)
        .json(&json!({
            "channelPoint": late_cp,
            "note": "the released attempt's channel turned up"
        }))
        .send()
        .await?;
    assert_eq!(mark_resp.status(), 200);
    let mark_json: Value = mark_resp.json().await?;
    assert_eq!(mark_json["status"], "OK");
    assert_eq!(mark_json["openAttempt"]["state"], "opened");
    assert_eq!(mark_json["openAttempt"]["channelPoint"], late_cp);
    assert_eq!(mark_json["request"]["id"], synth_req_id);
    assert_eq!(mark_json["request"]["state"], "opened");
    assert_eq!(mark_json["request"]["channelPoint"], late_cp);
    assert_eq!(mark_json["action"]["action"], "mark_attempt_opened");
    assert_eq!(mark_json["action"]["attemptId"], synth_attempt_id);
    assert_eq!(mark_json["action"]["channelPoint"], late_cp);

    // Watch for a while to confirm the worker opens nothing more for it.
    // The attempt is `opened` now, so it no longer counts towards wallet1's backoff: only
    // the request's `opened` state holds the worker back.
    tokio::time::sleep(NO_OPEN_WATCH).await;
    assert_eq!(
        app.db()
            .list_request_open_attempt_ids(synth_req_id)
            .await?
            .len(),
        1
    );
    assert_eq!(
        list_channels_with_peer(&mut ctx.dunder_lnd, &ctx.wallet1_pub)
            .await?
            .len(),
        w1_before.len()
    );
    let w1_pending: Vec<String> = ctx
        .dunder_lnd
        .lightning()
        .pending_channels(PendingChannelsRequest::default())
        .await?
        .into_inner()
        .pending_open_channels
        .into_iter()
        .filter_map(|p| p.channel)
        .filter(|c| c.remote_node_pub == ctx.wallet1_pub)
        .map(|c| c.channel_point)
        .collect();
    assert_eq!(w1_pending, vec![late_cp.clone()]);

    // --- Part D: an unexplained channel after a released attempt holds the request ---
    // lnd shows no memo for a closed channel, so the worker cannot tell a channel that the
    // released attempt's baseline does not explain from that attempt's own channel turning
    // up late. Here wallet3's newest channel is left out of the stored baseline. The worker
    // must not open again (guard 4) until an admin has acknowledged that channel.
    let w3_acceptor =
        AutoChannelAcceptor::start(ctx.wallet3_lnd.clone(), AcceptAction::Accept).await?;
    ctx.cluster.connect_peer("dunder", "wallet3").await?;
    let w3_before = list_channels_with_peer(&mut ctx.dunder_lnd, &ctx.wallet3_pub).await?;
    let (unexplained, explained) = w3_before
        .split_last()
        .ok_or("wallet3 has no channel with dunder")?;
    let unexplained_cp = unexplained.channel_point.clone();
    let w3_baseline_json = serde_json::to_string(
        &explained
            .iter()
            .map(|c| c.channel_point.clone())
            .collect::<Vec<_>>(),
    )?;
    let held_attempt_id = "c0ffeec0ffeec0ffeec0ffeec0ffee02".to_string();
    // Stored more than an hour ago, outside the backoff lookback: no backoff holds the
    // request, only guard 4 does.
    let held_req_id = seed_settled_request_with_released_attempt(
        app,
        &ctx.wallet3_pub,
        &held_attempt_id,
        0x64,
        30_000,
        w3_baseline_json,
        dunder::time::unix_now_secs() - 4_000,
    )
    .await?;
    let held_payment_hash = Preimage::from_bytes([0x64u8; 32]).payment_hash_hex();

    // Bad case: the worker passes many times and nothing is opened.
    tokio::time::sleep(NO_OPEN_WATCH).await;
    assert_eq!(
        app.db()
            .list_request_open_attempt_ids(held_req_id)
            .await?
            .len(),
        1,
        "guard 4 must hold a request while a channel is unexplained for its released attempt"
    );
    assert_eq!(
        list_channels_with_peer(&mut ctx.dunder_lnd, &ctx.wallet3_pub)
            .await?
            .len(),
        w3_before.len()
    );

    // Good case: once the admin acknowledges the channel on the released attempt, the
    // worker opens exactly one channel for the request.
    let ack_held = ctx
        .http
        .post(format!(
            "{base_url}/admin/api/open-attempts/{held_attempt_id}/acknowledge-channel"
        ))
        .header("x-forwarded-proto", "https")
        .header("origin", origin)
        .header("cookie", &cookie)
        .header("dunder-acting-admin", &admin_pk)
        .json(&json!({
            "channelPoint": unexplained_cp,
            "note": "an earlier request's channel, not this attempt's"
        }))
        .send()
        .await?;
    assert_eq!(ack_held.status(), 200);
    let (opened_req_id, _, held_opened_attempt) =
        wait_for_request_opened(app, &held_payment_hash, Duration::from_secs(30)).await?;
    assert_eq!(opened_req_id, held_req_id);
    assert_ne!(held_opened_attempt, held_attempt_id);
    wait_for_channel_count(&mut ctx.dunder_lnd, &ctx.wallet3_pub, w3_before.len() + 1).await?;
    w3_acceptor.stop().await;

    // --- Part C: cancel-settling bad case (lnd still has invoice) and good case (not found) ---
    // Create and pay a small regular invoice on dunder_lnd (1,000 sat) while storing a
    // `settling` request with invoice_amount_msat = 5,000,000 so the payment worker can
    // never advance it (settled HTLCs < invoice_amount_msat) and lnd permanently has it.
    let live_inv = ctx
        .dunder_lnd
        .lightning()
        .add_invoice(Invoice {
            value: 1_000,
            memo: "m6c live settling invoice".to_string(),
            ..Default::default()
        })
        .await?
        .into_inner();
    let live_pay = send_payment(ctx.payer_lnd.clone(), live_inv.payment_request, 1, 0).await?;
    assert_eq!(live_pay, Some(PaymentStatus::Succeeded as i32));
    let live_hash_hex = dunder::hex::encode(&live_inv.r_hash);

    let (settling_live_id, settling_missing_id): (i64, i64) = {
        let now = dunder::time::unix_now_secs();
        let live_hash = live_hash_hex.clone();
        app.db()
            .call(move |conn| {
                // Note: channel_request.preimage does not need to hash to payment_hash in SQLite
                // (it's only a 64-hex UNIQUE column), and the worker never reads preimage for a
                // SETTLED invoice.
                let live_req_id = match dunder::db::insert_channel_request_with_cap(
                    conn,
                    &NewChannelRequest {
                        kind: RequestKind::Purchase,
                        pubkey: format!("02{}", "d".repeat(64)),
                        payment_hash: live_hash,
                        preimage: Preimage::from_bytes([0x62u8; 32]),
                        invoice: Some("lnbc1m6clive".to_string()),
                        lnd_add_index: Some(live_inv.add_index.max(1)),
                        invoice_amount_msat: 5_000_000,
                        fee_msat: 5_000_000,
                        capacity_sat: 100_000,
                        push_sat: 0,
                        created_at: now,
                        expires_at: now + 600,
                    },
                    &|| now,
                    600,
                    100,
                    0,
                )? {
                    InsertRequestOutcome::Inserted { id, .. } => id,
                    other => {
                        return Err(dunder::db::DbError::CorruptData(format!(
                            "unexpected live settling insert: {other:?}"
                        )));
                    }
                };
                assert!(dunder::db::transition_request_state(
                    conn,
                    live_req_id,
                    RequestState::Registered,
                    RequestState::Settling,
                    &TransitionDetails {
                        now,
                        ..Default::default()
                    },
                )?);

                let missing_preimage = Preimage::from_bytes([0x63u8; 32]);
                let missing_req_id = match dunder::db::insert_channel_request_with_cap(
                    conn,
                    &NewChannelRequest {
                        kind: RequestKind::Purchase,
                        pubkey: format!("02{}", "f".repeat(64)),
                        payment_hash: missing_preimage.payment_hash_hex(),
                        preimage: missing_preimage,
                        invoice: Some("lnbc1m6cmissing".to_string()),
                        lnd_add_index: Some(999_888),
                        invoice_amount_msat: 5_000_000,
                        fee_msat: 5_000_000,
                        capacity_sat: 100_000,
                        push_sat: 0,
                        created_at: now,
                        expires_at: now + 600,
                    },
                    &|| now,
                    600,
                    100,
                    0,
                )? {
                    InsertRequestOutcome::Inserted { id, .. } => id,
                    other => {
                        return Err(dunder::db::DbError::CorruptData(format!(
                            "unexpected missing settling insert: {other:?}"
                        )));
                    }
                };
                assert!(dunder::db::transition_request_state(
                    conn,
                    missing_req_id,
                    RequestState::Registered,
                    RequestState::Settling,
                    &TransitionDetails {
                        now,
                        ..Default::default()
                    },
                )?);
                Ok((live_req_id, missing_req_id))
            })
            .await?
    };

    // Bad case 4: cancel-settling for a request whose invoice lnd still has is refused (409)
    // and writes nothing.
    let actions_before_cancel = count_admin_actions(app).await?;
    let bad_cancel = ctx
        .http
        .post(format!(
            "{base_url}/admin/api/requests/{settling_live_id}/cancel-settling"
        ))
        .header("x-forwarded-proto", "https")
        .header("origin", origin)
        .header("cookie", &cookie)
        .header("dunder-acting-admin", &admin_pk)
        .json(&json!({ "note": "should be refused because lnd has invoice" }))
        .send()
        .await?;
    assert_eq!(bad_cancel.status(), 409);
    let bad_cancel_json: Value = bad_cancel.json().await?;
    assert_eq!(bad_cancel_json["code"], "INVOICE_EXISTS_ON_LND");
    assert_eq!(count_admin_actions(app).await?, actions_before_cancel);
    assert_eq!(
        app.db()
            .get_channel_request(settling_live_id)
            .await?
            .ok_or("live settling request missing")?
            .state,
        RequestState::Settling
    );

    // Good case: cancel-settling for a request whose invoice lnd does not have succeeds (200).
    let good_cancel = ctx
        .http
        .post(format!(
            "{base_url}/admin/api/requests/{settling_missing_id}/cancel-settling"
        ))
        .header("x-forwarded-proto", "https")
        .header("origin", origin)
        .header("cookie", &cookie)
        .header("dunder-acting-admin", &admin_pk)
        .json(&json!({ "note": "invoice absent from lnd" }))
        .send()
        .await?;
    assert_eq!(good_cancel.status(), 200);
    let good_cancel_json: Value = good_cancel.json().await?;
    assert_eq!(good_cancel_json["status"], "OK");
    assert_eq!(good_cancel_json["request"]["state"], "cancelled");
    assert_eq!(
        good_cancel_json["action"]["action"],
        "cancel_settling_request"
    );
    assert_eq!(count_admin_actions(app).await?, actions_before_cancel + 1);

    eprintln!(
        "scenario 6 (M6c admin resolution) done in {:?}",
        started.elapsed()
    );
    Ok(())
}

async fn setup_test_ctx(cluster: TestCluster, temp_dir: &TempDir) -> DynResult<(TestCtx, i64)> {
    cluster
        .fund_nodes_with_amount(
            [
                "dunder", "dunder", "dunder", "dunder", "dunder", "dunder", "dunder", "dunder",
                "payer", "payer", "wallet4",
            ],
            0.05,
        )
        .await?;

    cluster
        .open_channel_with_amount("payer", "dunder", 400_000)
        .await?;
    cluster
        .open_channel_with_amount("payer", "dunder", 400_000)
        .await?;

    cluster
        .connect_peers(&[
            ("wallet1", "dunder"),
            ("wallet2", "dunder"),
            ("wallet3", "dunder"),
            ("wallet4", "dunder"),
            ("router", "dunder"),
        ])
        .await?;

    let pubkey_of = |alias: &str| -> DynResult<String> {
        Ok(cluster
            .node(alias)
            .ok_or_else(|| format!("missing node {alias}"))?
            .lnd()
            .public_key
            .clone())
    };
    let wallet1_pub = pubkey_of("wallet1")?;
    let wallet2_pub = pubkey_of("wallet2")?;
    let wallet3_pub = pubkey_of("wallet3")?;
    let wallet4_pub = pubkey_of("wallet4")?;
    let router_pub = pubkey_of("router")?;

    let (mut config, _) = write_dunder_config(&cluster, "dunder", temp_dir.path()).await?;
    config.on_chain_fee.user_fee_percent = 0;
    config.receive.max_payment_sat = 200_000;
    config.receive.extra_channel_capacity_sat = 10_000;
    config.purchase.min_channel_capacity_sat = 50_000;
    config.purchase.max_channel_capacity_sat = 500_000;
    config.purchase.base_fee_sat = 1_000;
    config.purchase.fee_rate_ppm = 5_000;
    config.channel.opening_enabled = true;
    config.channel.zero_conf = true;
    config.channel.taproot = true;
    config.limits.trusted_proxies = vec!["127.0.0.1".to_string()];

    let clients = cluster.connect_nodes().await?;
    let mut dunder_lnd = clients.get_cloned("dunder").ok_or("dunder client")?;
    let payer_lnd = clients.get_cloned("payer").ok_or("payer client")?;
    let wallet1_lnd = clients.get_cloned("wallet1").ok_or("wallet1 client")?;
    let wallet2_lnd = clients.get_cloned("wallet2").ok_or("wallet2 client")?;
    let wallet3_lnd = clients.get_cloned("wallet3").ok_or("wallet3 client")?;
    let wallet4_lnd = clients.get_cloned("wallet4").ok_or("wallet4 client")?;
    let router_lnd = clients.get_cloned("router").ok_or("router client")?;

    let initial_onchain = total_onchain_balance_sat(&mut dunder_lnd).await?;
    let (initial_chan_local, initial_chan_commit) =
        total_all_channels_local_and_commit_sat(&mut dunder_lnd).await?;
    let initial_total_sat = initial_onchain + initial_chan_local + initial_chan_commit;

    let http = Client::builder().timeout(Duration::from_secs(20)).build()?;

    Ok((
        TestCtx {
            cluster,
            config,
            timings: test_channel_timings(),
            http,
            dunder_lnd,
            payer_lnd,
            wallet1_lnd,
            wallet2_lnd,
            wallet3_lnd,
            wallet4_lnd,
            router_lnd,
            wallet1_pub,
            wallet2_pub,
            wallet3_pub,
            wallet4_pub,
            router_pub,
        },
        initial_total_sat,
    ))
}

/// Runs all M4 channel-opening end-to-end scenarios on one shared 7-node regtest cluster.
#[tokio::test]
async fn channel_opening_lifecycle_reconciliation_and_safety_invariants() {
    let nodes = [
        dunder_lnd_node("dunder"),
        NodeConfig::new("payer"),
        wallet_lnd_node("wallet1"),
        wallet_lnd_node("wallet2"),
        wallet_lnd_node("wallet3"),
        wallet_lnd_node("wallet4"),
        // A peer that only ever has a public channel with Dunder (scenario 5).
        NodeConfig::new("router"),
    ];

    with_cluster(nodes, |cluster| async move {
        let started = Instant::now();
        let temp_dir = TempDir::new("channels").expect("create temp dir");
        let (mut ctx, initial_total_sat) = Box::pin(setup_test_ctx(cluster, &temp_dir))
            .await
            .expect("setup e2e cluster");

        let app = Box::pin(App::start_with_timings(
            ctx.config.clone(),
            ctx.timings,
            fast_payment_timings(),
        ))
        .await
        .expect("start dunder");
        let app = Box::pin(scenario_1_max_amount_and_idempotency(&mut ctx, app))
            .await
            .expect("scenario 1");
        Box::pin(scenario_2_mpp_product_b_and_unpaid_cancelled_claim(
            &mut ctx, &app,
        ))
        .await
        .expect("scenario 2");
        Box::pin(scenario_3_wallet_rejects_backoff_then_accepts(
            &mut ctx, &app,
        ))
        .await
        .expect("scenario 3");
        let app = Box::pin(scenario_4a_stop_mid_open_then_accept(&mut ctx, app))
            .await
            .expect("scenario 4a");
        let app = Box::pin(scenario_4b_stop_mid_open_then_reject(&mut ctx, app))
            .await
            .expect("scenario 4b");
        Box::pin(verify_global_financial_invariants(
            &mut ctx,
            &app,
            initial_total_sat,
        ))
        .await
        .expect("financial invariants");
        let app = Box::pin(scenario_5_node_policy_forwards(&mut ctx, app))
            .await
            .expect("scenario 5 (node policy)");

        // Scenario 6 runs on an app with its own, longer rejected release delay.
        app.shutdown().await.expect("shutdown before scenario 6");
        ctx.timings.rejected_release_delay_secs = SCENARIO_6_REJECTED_RELEASE_DELAY_SECS;
        let app = Box::pin(App::start_with_timings(
            ctx.config.clone(),
            ctx.timings,
            fast_payment_timings(),
        ))
        .await
        .expect("start dunder for scenario 6");
        Box::pin(scenario_6_admin_resolution(&mut ctx, &app))
            .await
            .expect("scenario 6 (M6c admin resolution)");

        app.shutdown().await.expect("final shutdown");
        eprintln!(
            "all M4/M5/M6c channel, node-policy, and admin-resolution e2e scenarios passed in {:?}",
            started.elapsed()
        );
        ctx.cluster
    })
    .await;
}
