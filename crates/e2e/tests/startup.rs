use dunder::AppError;
use dunder::lnd::LndError;
use dunder_e2e::{
    STORE_FINAL_HTLC_RESOLUTIONS_ARG, TempDir, dunder_lnd_node, start_dunder_for_node, with_cluster,
};
use spawn_lnd::NodeConfig;

/// Runs startup scenarios against a shared three-node regtest cluster:
/// 1. Good case: lnd has `--store-final-htlc-resolutions` and zero-conf/taproot flags; Dunder starts.
/// 2. Bad case: lnd lacks `--store-final-htlc-resolutions`; Dunder refuses to start.
/// 3. Bad case: lnd has `--store-final-htlc-resolutions` but lacks zero-conf/taproot flags;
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

        // 2. Bad case: Dunder refuses to start when store-final-htlc-resolutions is disabled.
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

        // 3. Bad case: Dunder refuses to start when zero-conf/taproot feature bits are absent.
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
