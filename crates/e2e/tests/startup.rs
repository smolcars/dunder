use dunder::AppError;
use dunder::lnd::LndError;
use dunder_e2e::{
    STORE_FINAL_HTLC_RESOLUTIONS_ARG, TempDir, dunder_lnd_node, start_dunder_for_node, with_cluster,
};
use lnd_grpc_rust::lnrpc::{GetInfoRequest, SendCoinsRequest};
use lnd_grpc_rust::routerrpc::SendPaymentRequest;
use spawn_lnd::NodeConfig;

fn assert_macaroon_permission_denied(rpc: &str, err: &lnd_grpc_rust::LndClientError) {
    let msg = err.message().to_ascii_lowercase();
    assert!(
        msg.contains("permission denied"),
        "{rpc} with restricted macaroon must be refused with permission denied, got code={:?} message={:?}",
        err.code(),
        err.message()
    );
}

/// Runs startup scenarios against a shared three-node regtest cluster:
/// 1. Good case: lnd has `--store-final-htlc-resolutions` and zero-conf/taproot flags; Dunder starts
///    with its restricted macaroon baked from `deploy/lnd-macaroon-permissions.txt`.
/// 2. Bad case (macaroon): with that same restricted macaroon, calls Dunder never makes and that
///    would move funds out (`SendCoins`, `SendPaymentV2`) are refused by lnd with permission denied.
/// 3. Bad case: lnd lacks `--store-final-htlc-resolutions`; Dunder refuses to start.
/// 4. Bad case: lnd has `--store-final-htlc-resolutions` but lacks zero-conf/taproot flags;
///    Dunder refuses to start with `LndError::MissingFeature`.
#[tokio::test]
async fn startup_verifies_lnd_connection_and_htlc_resolution_flag() {
    let nodes = [
        dunder_lnd_node("with-resolutions"),
        NodeConfig::new("without-resolutions"),
        NodeConfig::new("without-features").with_lnd_arg(STORE_FINAL_HTLC_RESOLUTIONS_ARG),
    ];

    with_cluster(nodes, |cluster| async move {
        let temp_dir = TempDir::new("startup").expect("create temp dir");

        // 1. Good case: Dunder starts against lnd with store-final-htlc-resolutions and channel features.
        let expected_pubkey = cluster
            .node("with-resolutions")
            .expect("with-resolutions node")
            .lnd()
            .public_key
            .clone();

        let app = start_dunder_for_node(&cluster, "with-resolutions", temp_dir.path())
            .await
            .expect("dunder should start when required lnd flags are enabled");

        assert_eq!(app.node_info().identity_pubkey, expected_pubkey);
        assert!(app.node_info().synced_to_chain);
        app.shutdown().await.expect("clean shutdown");

        // 2. Bad case (restricted macaroon): money-sending RPCs must be rejected by lnd's
        //    macaroon interceptor before reaching the handler.
        let mut restricted = cluster
            .connect_with_dunder_macaroon("with-resolutions")
            .await
            .expect("connect with restricted dunder macaroon");

        let info = restricted
            .lightning()
            .get_info(GetInfoRequest {})
            .await
            .expect("GetInfo must work with restricted macaroon")
            .into_inner();
        assert_eq!(info.identity_pubkey, expected_pubkey);

        let send_coins_err = restricted
            .lightning()
            .send_coins(SendCoinsRequest {
                addr: "bcrt1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqdku202".to_string(),
                amount: 10_000,
                ..Default::default()
            })
            .await
            .expect_err("SendCoins must be refused with restricted macaroon");
        eprintln!("observed restricted macaroon refusal (SendCoins): {send_coins_err}");
        assert_macaroon_permission_denied("SendCoins", &send_coins_err);

        let send_payment_err = match restricted
            .router()
            .send_payment_v2(SendPaymentRequest {
                amt: 1_000,
                timeout_seconds: 5,
                ..Default::default()
            })
            .await
        {
            Ok(resp) => resp
                .into_inner()
                .message()
                .await
                .expect_err("SendPaymentV2 stream must be refused with restricted macaroon"),
            Err(err) => err,
        };
        eprintln!("observed restricted macaroon refusal (SendPaymentV2): {send_payment_err}");
        assert_macaroon_permission_denied("SendPaymentV2", &send_payment_err);

        // 3. Bad case: Dunder refuses to start when store-final-htlc-resolutions is disabled.
        let err = start_dunder_for_node(&cluster, "without-resolutions", temp_dir.path())
            .await
            .expect_err("dunder must refuse to start without store-final-htlc-resolutions");

        eprintln!("observed startup refusal error (htlc resolutions): {err}");
        assert!(
            matches!(
                err,
                AppError::Lnd(LndError::StoreFinalHtlcResolutionsDisabled { .. })
            ),
            "expected StoreFinalHtlcResolutionsDisabled, got: {err:?}"
        );

        // 4. Bad case: Dunder refuses to start when zero-conf/taproot feature bits are absent.
        let err = start_dunder_for_node(&cluster, "without-features", temp_dir.path())
            .await
            .expect_err("dunder must refuse to start without required channel features");

        eprintln!("observed startup refusal error (channel features): {err}");
        assert!(
            matches!(err, AppError::Lnd(LndError::MissingFeature { .. })),
            "expected MissingFeature, got: {err:?}"
        );

        cluster
    })
    .await;
}
