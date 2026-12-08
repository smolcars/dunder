use std::sync::Arc;

use ::lightning_box::hub::{CloseReason, Hub, HubCountersSnapshot};
use ::lightning_box::{
    ADMIN_FAIL_WITHDRAWAL_EXPIRY_GRACE_SECS, BOX_SECS_PER_DAY, BoxAdminAction, BoxDailyStats,
    BoxDailyStatsDay, BoxOverviewDb, BoxPayment, BoxPaymentHtlc, BoxPaymentState,
    BoxPaymentWithParts, BoxUser, BoxUserFilter, BoxWithdrawal, BoxWithdrawalState,
    CreditPaymentOutcome, FailWithdrawalOutcome, LndWithdrawalReport, MAX_ALIAS_LEN,
    RemoveUserOutcome, SetBoxPauseOutcome, SetUserBlockedOutcome, store,
};
use http_body_util::Full;
use hyper::body::Bytes;
use hyper::{Response, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use crate::admin::auth::validate_optional_action_note;
use crate::admin::http::{
    ADMIN_LND_CHECK_TIMEOUT, AuthenticatedAdmin, DEFAULT_PAGE_LIMIT, lnd_unavailable_response,
    parse_actions_query, parse_daily_stats_query, parse_page_limit, parse_positive_i64,
    unauthorized_response,
};
use crate::cache::SingleFlightCache;
use crate::client_ip::ClientKey;
use crate::db::{AdminSession, AdminWriteOutcome, DbError};
use crate::hex;
use crate::http::{
    HttpState, error_response, internal_error_response, json_response, parse_json_object,
};
use crate::lightning_box::{LightningBoxRuntime, LightningBoxSwitch};
use crate::time;

pub(super) const PATH_BOX_OVERVIEW: &str = "/admin/api/box/overview";
pub(super) const PATH_BOX_PREFIX: &str = "/admin/api/box/";

const MAX_USER_DETAIL_PAYMENTS: usize = 20;
const MAX_USER_DETAIL_WITHDRAWALS: usize = 20;

/// Authenticated Lightning Box admin routes under `/admin/api/box/` other than `overview`.
///
/// When Lightning Box is switched off in the config file, every route here answers `404 NOT_FOUND`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BoxAdminRoute<'a> {
    UsersList,
    UserDetail(&'a str),
    UserBlock(&'a str),
    UserUnblock(&'a str),
    UserRemove(&'a str),
    PaymentsList,
    PaymentCredit(&'a str),
    WithdrawalsList,
    WithdrawalFail(&'a str),
    ActionsList,
    StatsDaily,
    Paused,
    WithdrawalsPaused,
}

impl<'a> BoxAdminRoute<'a> {
    /// Matches the path suffix after `/admin/api/box/`.
    pub(super) fn match_suffix(rest: &'a str) -> Option<Self> {
        let one_segment = |s: &'a str| !s.is_empty() && !s.contains('/') && !s.contains('%');
        match rest {
            "users" => Some(Self::UsersList),
            "payments" => Some(Self::PaymentsList),
            "withdrawals" => Some(Self::WithdrawalsList),
            "actions" => Some(Self::ActionsList),
            "stats/daily" => Some(Self::StatsDaily),
            "paused" => Some(Self::Paused),
            "withdrawals-paused" => Some(Self::WithdrawalsPaused),
            _ => {
                if let Some(sub) = rest.strip_prefix("users/") {
                    if let Some((id, action)) = sub.split_once('/') {
                        if !one_segment(id) {
                            return None;
                        }
                        return match action {
                            "block" => Some(Self::UserBlock(id)),
                            "unblock" => Some(Self::UserUnblock(id)),
                            "remove" => Some(Self::UserRemove(id)),
                            _ => None,
                        };
                    }
                    return one_segment(sub).then_some(Self::UserDetail(sub));
                }
                if let Some(sub) = rest.strip_prefix("payments/") {
                    let (id, action) = sub.split_once('/')?;
                    return (one_segment(id) && action == "credit")
                        .then_some(Self::PaymentCredit(id));
                }
                if let Some(sub) = rest.strip_prefix("withdrawals/") {
                    let (id, action) = sub.split_once('/')?;
                    return (one_segment(id) && action == "fail")
                        .then_some(Self::WithdrawalFail(id));
                }
                None
            }
        }
    }

    pub(super) const fn allow_header(&self) -> &'static str {
        match self {
            Self::UsersList
            | Self::UserDetail(_)
            | Self::PaymentsList
            | Self::WithdrawalsList
            | Self::ActionsList
            | Self::StatsDaily => "GET",
            Self::Paused
            | Self::WithdrawalsPaused
            | Self::UserBlock(_)
            | Self::UserUnblock(_)
            | Self::UserRemove(_)
            | Self::PaymentCredit(_)
            | Self::WithdrawalFail(_) => "POST",
        }
    }

    pub(super) const fn takes_query(&self) -> bool {
        matches!(
            self,
            Self::UsersList
                | Self::PaymentsList
                | Self::WithdrawalsList
                | Self::ActionsList
                | Self::StatsDaily
        )
    }
}

/// Dispatches a Lightning Box admin route after session authentication and query rejection
/// have already passed.
pub(super) async fn dispatch_box_route(
    state: &HttpState,
    auth: &AuthenticatedAdmin,
    route: BoxAdminRoute<'_>,
    query: Option<&str>,
    body: Option<&[u8]>,
) -> Response<Full<Bytes>> {
    let Some(lb) = &state.lightning_box else {
        return error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "Not found.", None);
    };

    match route {
        BoxAdminRoute::UsersList => handle_list_users(state, lb, query).await,
        BoxAdminRoute::UserDetail(id_str) => handle_user_detail(state, lb, id_str).await,
        BoxAdminRoute::UserBlock(id_str) => {
            handle_set_user_blocked(state, lb, auth, id_str, true, body.unwrap_or(&[])).await
        }
        BoxAdminRoute::UserUnblock(id_str) => {
            handle_set_user_blocked(state, lb, auth, id_str, false, body.unwrap_or(&[])).await
        }
        BoxAdminRoute::UserRemove(id_str) => {
            handle_remove_user(state, lb, auth, id_str, body.unwrap_or(&[])).await
        }
        BoxAdminRoute::PaymentsList => handle_list_payments(state, query).await,
        BoxAdminRoute::PaymentCredit(id_str) => {
            handle_credit_payment(state, lb, auth, id_str, body.unwrap_or(&[])).await
        }
        BoxAdminRoute::WithdrawalsList => handle_list_withdrawals(state, query).await,
        BoxAdminRoute::WithdrawalFail(id_str) => {
            handle_fail_withdrawal(state, lb, auth, id_str, body.unwrap_or(&[])).await
        }
        BoxAdminRoute::ActionsList => handle_list_box_actions(state, query).await,
        BoxAdminRoute::StatsDaily => handle_box_daily_stats(state, query).await,
        BoxAdminRoute::Paused => handle_set_paused(state, lb, auth, body.unwrap_or(&[])).await,
        BoxAdminRoute::WithdrawalsPaused => {
            handle_set_withdrawals_paused(state, lb, auth, body.unwrap_or(&[])).await
        }
    }
}

/// Side effects applied inside the database worker immediately after a Lightning Box admin
/// transaction commits, so a client disconnecting after dispatch cannot leave stale switches,
/// caches, connections, or workers.
#[derive(Debug, Default)]
struct BoxAdminActionEffects {
    set_paused: Option<bool>,
    set_withdrawals_paused: Option<bool>,
    close_user: Option<(String, CloseReason)>,
    send_balance: Option<(String, i64)>,
    invalidate_box_overview: bool,
}

struct BoxAdminActionHandles {
    switch: LightningBoxSwitch,
    hub: Hub<ClientKey>,
    withdrawal_wake: Arc<Notify>,
    admin_box_overview_cache: SingleFlightCache<(), BoxOverviewDb, ()>,
}

impl BoxAdminActionHandles {
    fn from_state(state: &HttpState, lb: &LightningBoxRuntime) -> Self {
        Self {
            switch: lb.switch.clone(),
            hub: lb.hub.clone(),
            withdrawal_wake: Arc::clone(&lb.withdrawal_wake),
            admin_box_overview_cache: state.admin_box_overview_cache.clone(),
        }
    }

    fn apply(&self, effects: BoxAdminActionEffects) {
        if let Some(paused) = effects.set_paused {
            // Set the switch BEFORE closing connections so a concurrent `run_ws_connection`
            // that authenticates after `close_all` is guaranteed to see `is_paused() == true`.
            self.switch.set_paused(paused);
            if paused {
                self.hub.close_all(CloseReason::Paused);
            }
        }
        if let Some(paused) = effects.set_withdrawals_paused {
            self.switch.set_withdrawals_paused(paused);
            if !paused {
                self.withdrawal_wake.notify_one();
            }
        }
        if let Some((pubkey, reason)) = effects.close_user {
            self.hub.close_user(&pubkey, reason);
        }
        if let Some((pubkey, balance_msat)) = effects.send_balance {
            if let Ok(balance_u64) = u64::try_from(balance_msat) {
                self.hub.send_balance(&pubkey, balance_u64);
            } else {
                log::error!("refusing to push negative balance_msat={balance_msat} to {pubkey}");
            }
        }
        if effects.invalidate_box_overview {
            self.admin_box_overview_cache.invalidate();
        }
    }
}

async fn run_box_admin_action<T, F, E>(
    state: &HttpState,
    lb: &LightningBoxRuntime,
    auth: &AuthenticatedAdmin,
    write: F,
    after_commit: E,
) -> Result<AdminWriteOutcome<T>, DbError>
where
    T: Send + 'static,
    F: FnOnce(&rusqlite::Transaction<'_>, &AdminSession, i64) -> Result<T, DbError>
        + Send
        + 'static,
    E: FnOnce(&T) -> Option<BoxAdminActionEffects> + Send + 'static,
{
    let handles = BoxAdminActionHandles::from_state(state, lb);
    state
        .db
        .with_authenticated_admin_tx_and_after_commit(auth.token_hash.clone(), write, move |done| {
            if let Some(effects) = after_commit(done) {
                handles.apply(effects);
            }
        })
        .await
}

// --- DTOs ---

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxOverviewDisabledResponse {
    status: &'static str,
    enabled: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxOverviewUsersDto {
    total: u64,
    blocked: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxOverviewConnectionsDto {
    authenticated: usize,
    unauthenticated: usize,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxOverviewPaymentsDto {
    unpaid: u64,
    settled: u64,
    review: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxOverviewWithdrawalsDto {
    reserved: u64,
    sent: u64,
    unknown: u64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxOverviewForwardingDto {
    answered: u64,
    refused_by_wallet: u64,
    timed_out: u64,
    wallet_offline: u64,
}

impl From<HubCountersSnapshot> for BoxOverviewForwardingDto {
    fn from(c: HubCountersSnapshot) -> Self {
        Self {
            answered: c.answered,
            refused_by_wallet: c.refused_by_wallet,
            timed_out: c.timed_out,
            wallet_offline: c.wallet_offline,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxOverviewEnabledResponse {
    status: &'static str,
    enabled: bool,
    custodial_enabled: bool,
    withdrawals_enabled: bool,
    paused: bool,
    withdrawals_paused: bool,
    users: BoxOverviewUsersDto,
    connections: BoxOverviewConnectionsDto,
    total_owed_msat: i64,
    payments: BoxOverviewPaymentsDto,
    withdrawals: BoxOverviewWithdrawalsDto,
    forwarding: BoxOverviewForwardingDto,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxUserDto {
    id: i64,
    alias: String,
    pubkey: String,
    blocked: bool,
    created_at: i64,
    connected: bool,
    balance_msat: i64,
}

impl BoxUserDto {
    fn from_parts(user: BoxUser, balance_msat: i64, hub: &Hub<ClientKey>) -> Self {
        let connected = hub.is_connected(&user.pubkey);
        Self {
            id: user.id,
            alias: user.alias,
            pubkey: user.pubkey,
            blocked: user.blocked,
            created_at: user.created_at,
            connected,
            balance_msat,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxPaymentPartDto {
    /// Decimal string because lnd alias SCIDs exceed JS `Number.MAX_SAFE_INTEGER`.
    chan_id: String,
    htlc_index: String,
    amount_msat: i64,
    resolution: &'static str,
    offchain: Option<bool>,
}

impl From<BoxPaymentHtlc> for BoxPaymentPartDto {
    fn from(p: BoxPaymentHtlc) -> Self {
        Self {
            chan_id: p.chan_id.to_string(),
            htlc_index: p.htlc_index.to_string(),
            amount_msat: p.amount_msat,
            resolution: p.resolution.as_str(),
            offchain: p.offchain,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxPaymentDto {
    id: i64,
    user_id: i64,
    payment_hash: String,
    amount_msat: i64,
    comment: Option<String>,
    state: &'static str,
    lnd_add_index: Option<u64>,
    expires_at: i64,
    credited_msat: Option<i64>,
    created_at: i64,
    updated_at: i64,
    parts: Option<Vec<BoxPaymentPartDto>>,
}

impl BoxPaymentDto {
    fn from_payment(p: BoxPayment, parts: Option<Vec<BoxPaymentHtlc>>) -> Self {
        Self {
            id: p.id,
            user_id: p.user_id,
            payment_hash: p.payment_hash,
            amount_msat: p.amount_msat,
            comment: p.comment,
            state: p.state.as_str(),
            lnd_add_index: p.lnd_add_index,
            expires_at: p.expires_at,
            credited_msat: p.credited_msat,
            created_at: p.created_at,
            updated_at: p.updated_at,
            parts: parts.map(|v| v.into_iter().map(BoxPaymentPartDto::from).collect()),
        }
    }
}

impl From<BoxPaymentWithParts> for BoxPaymentDto {
    fn from(p: BoxPaymentWithParts) -> Self {
        Self::from_payment(p.payment, p.parts)
    }
}

/// Admin view of a `box_withdrawal` row. Intentionally omits `payment_request`.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxWithdrawalDto {
    id: i64,
    user_id: i64,
    payment_hash: String,
    amount_msat: i64,
    state: &'static str,
    failure: Option<&'static str>,
    lnd_failure_reason: Option<&'static str>,
    expires_at: i64,
    unknown_since: Option<i64>,
    created_at: i64,
    updated_at: i64,
}

impl From<BoxWithdrawal> for BoxWithdrawalDto {
    fn from(w: BoxWithdrawal) -> Self {
        Self {
            id: w.id,
            user_id: w.user_id,
            payment_hash: w.payment_hash,
            amount_msat: w.amount_msat,
            state: w.state.as_str(),
            failure: w.failure.map(|f| f.as_str()),
            lnd_failure_reason: w.lnd_failure_reason.map(|r| r.as_str()),
            expires_at: w.expires_at,
            unknown_since: w.unknown_since,
            created_at: w.created_at,
            updated_at: w.updated_at,
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxAdminActionDto {
    id: i64,
    action: &'static str,
    admin_pubkey: String,
    admin_name: String,
    user_pubkey: Option<String>,
    user_alias: Option<String>,
    payment_id: Option<i64>,
    withdrawal_id: Option<i64>,
    amount_msat: Option<i64>,
    lnd_restarted: Option<bool>,
    payment_history_intact: Option<bool>,
    note: Option<String>,
    created_at: i64,
}

impl From<BoxAdminAction> for BoxAdminActionDto {
    fn from(a: BoxAdminAction) -> Self {
        Self {
            id: a.id,
            action: a.action.as_str(),
            admin_pubkey: a.admin_pubkey,
            admin_name: a.admin_name,
            user_pubkey: a.user_pubkey,
            user_alias: a.user_alias,
            payment_id: a.payment_id,
            withdrawal_id: a.withdrawal_id,
            amount_msat: a.amount_msat,
            lnd_restarted: a.lnd_restarted,
            payment_history_intact: a.history_intact,
            note: a.note,
            created_at: a.created_at,
        }
    }
}

// --- Read handlers ---

pub(super) async fn handle_box_overview(state: &HttpState) -> Response<Full<Bytes>> {
    let Some(lb) = &state.lightning_box else {
        return json_response(
            StatusCode::OK,
            &BoxOverviewDisabledResponse {
                status: "OK",
                enabled: false,
            },
        );
    };

    let overview: BoxOverviewDb = match state
        .admin_box_overview_cache
        .get_or_load((), || async {
            state
                .db
                .call(|conn| Ok(store::get_box_overview(conn)?))
                .await
                .map_err(|err| {
                    log::error!("failed to load Lightning Box admin overview: {err}");
                })
        })
        .await
    {
        Ok(o) => o,
        Err(()) => return internal_error_response(),
    };

    // Read switches and hub counters live outside the 5-second database cache.
    json_response(
        StatusCode::OK,
        &BoxOverviewEnabledResponse {
            status: "OK",
            enabled: true,
            custodial_enabled: lb.custodial.is_some(),
            withdrawals_enabled: lb.switch.withdrawals_config_enabled(),
            paused: lb.switch.is_paused(),
            withdrawals_paused: lb.switch.is_withdrawals_paused(),
            users: BoxOverviewUsersDto {
                total: overview.users_total,
                blocked: overview.users_blocked,
            },
            connections: BoxOverviewConnectionsDto {
                authenticated: lb.hub.connected_count(),
                unauthenticated: lb.hub.unauthenticated_count(),
            },
            total_owed_msat: overview.total_owed_msat,
            payments: BoxOverviewPaymentsDto {
                unpaid: overview.payments_unpaid,
                settled: overview.payments_settled,
                review: overview.payments_review,
            },
            withdrawals: BoxOverviewWithdrawalsDto {
                reserved: overview.withdrawals_reserved,
                sent: overview.withdrawals_sent,
                unknown: overview.withdrawals_unknown,
            },
            forwarding: BoxOverviewForwardingDto::from(lb.hub.counters()),
        },
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OwnedBoxUserFilter {
    ExactPubkey(String),
    AliasPrefix(String),
}

impl OwnedBoxUserFilter {
    fn as_ref(&self) -> BoxUserFilter<'_> {
        match self {
            Self::ExactPubkey(pk) => BoxUserFilter::ExactPubkey(pk),
            Self::AliasPrefix(prefix) => BoxUserFilter::AliasPrefix(prefix),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BoxUsersQuery {
    filter: Option<OwnedBoxUserFilter>,
    before_id: Option<i64>,
    limit: usize,
}

fn parse_box_users_query(query: Option<&str>) -> Option<BoxUsersQuery> {
    let mut filter: Option<OwnedBoxUserFilter> = None;
    let mut before_id: Option<i64> = None;
    let mut limit: Option<usize> = None;

    if let Some(q) = query
        && !q.is_empty()
    {
        for pair in q.split('&') {
            let (name, value) = pair.split_once('=')?;
            if value.is_empty() {
                return None;
            }
            match name {
                "q" => {
                    if filter.is_some() {
                        return None;
                    }
                    if hex::is_lower_hex(value, 66) {
                        filter = Some(OwnedBoxUserFilter::ExactPubkey(value.to_string()));
                    } else if (1..=MAX_ALIAS_LEN).contains(&value.len())
                        && value.bytes().all(|b| b.is_ascii_alphanumeric())
                    {
                        filter = Some(OwnedBoxUserFilter::AliasPrefix(value.to_ascii_lowercase()));
                    } else {
                        return None;
                    }
                }
                "beforeId" => {
                    if before_id.is_some() {
                        return None;
                    }
                    before_id = Some(parse_positive_i64(value)?);
                }
                "limit" => {
                    if limit.is_some() {
                        return None;
                    }
                    limit = Some(parse_page_limit(value)?);
                }
                _ => return None,
            }
        }
    }

    // An alias search is answered in alphabetical order and has no further page.
    if matches!(filter, Some(OwnedBoxUserFilter::AliasPrefix(_))) && before_id.is_some() {
        return None;
    }

    Some(BoxUsersQuery {
        filter,
        before_id,
        limit: limit.unwrap_or(DEFAULT_PAGE_LIMIT),
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxUsersListResponse {
    status: &'static str,
    users: Vec<BoxUserDto>,
    next_before_id: Option<i64>,
}

async fn handle_list_users(
    state: &HttpState,
    lb: &LightningBoxRuntime,
    query: Option<&str>,
) -> Response<Full<Bytes>> {
    let Some(parsed) = parse_box_users_query(query) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Invalid query parameters for Lightning Box users list.",
            None,
        );
    };

    let page = match state
        .db
        .call(move |conn| {
            Ok(store::list_users(
                conn,
                parsed.filter.as_ref().map(OwnedBoxUserFilter::as_ref),
                parsed.before_id,
                parsed.limit,
            )?)
        })
        .await
    {
        Ok(p) => p,
        Err(err) => {
            log::error!("failed to list Lightning Box users: {err}");
            return internal_error_response();
        }
    };

    json_response(
        StatusCode::OK,
        &BoxUsersListResponse {
            status: "OK",
            users: page
                .users
                .into_iter()
                .map(|u| BoxUserDto::from_parts(u.user, u.balance_msat, &lb.hub))
                .collect(),
            next_before_id: page.next_before_id,
        },
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxUserDetailResponse {
    status: &'static str,
    user: BoxUserDto,
    payments: Vec<BoxPaymentDto>,
    payments_truncated: bool,
    withdrawals: Vec<BoxWithdrawalDto>,
    withdrawals_truncated: bool,
}

async fn handle_user_detail(
    state: &HttpState,
    lb: &LightningBoxRuntime,
    id_str: &str,
) -> Response<Full<Bytes>> {
    let Some(user_id) = parse_positive_i64(id_str) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "User id must be a positive integer.",
            None,
        );
    };

    let detail = match state
        .db
        .call(move |conn| {
            Ok(store::get_user_detail(
                conn,
                user_id,
                MAX_USER_DETAIL_PAYMENTS,
                MAX_USER_DETAIL_WITHDRAWALS,
            )?)
        })
        .await
    {
        Ok(Some(d)) => d,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "User not found.", None);
        }
        Err(err) => {
            log::error!("failed to load Lightning Box user detail id={user_id}: {err}");
            return internal_error_response();
        }
    };

    json_response(
        StatusCode::OK,
        &BoxUserDetailResponse {
            status: "OK",
            user: BoxUserDto::from_parts(detail.user, detail.balance_msat, &lb.hub),
            payments: detail
                .payments
                .into_iter()
                .map(BoxPaymentDto::from)
                .collect(),
            payments_truncated: detail.payments_truncated,
            withdrawals: detail
                .withdrawals
                .into_iter()
                .map(BoxWithdrawalDto::from)
                .collect(),
            withdrawals_truncated: detail.withdrawals_truncated,
        },
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BoxPaymentsQuery {
    state: Option<BoxPaymentState>,
    user_id: Option<i64>,
    before_id: Option<i64>,
    limit: usize,
}

fn parse_box_payments_query(query: Option<&str>) -> Option<BoxPaymentsQuery> {
    let mut state: Option<BoxPaymentState> = None;
    let mut user_id: Option<i64> = None;
    let mut before_id: Option<i64> = None;
    let mut limit: Option<usize> = None;

    if let Some(q) = query
        && !q.is_empty()
    {
        for pair in q.split('&') {
            let (name, value) = pair.split_once('=')?;
            if value.is_empty() {
                return None;
            }
            match name {
                "state" => {
                    if state.is_some() {
                        return None;
                    }
                    state = Some(BoxPaymentState::parse(value)?);
                }
                "userId" => {
                    if user_id.is_some() {
                        return None;
                    }
                    user_id = Some(parse_positive_i64(value)?);
                }
                "beforeId" => {
                    if before_id.is_some() {
                        return None;
                    }
                    before_id = Some(parse_positive_i64(value)?);
                }
                "limit" => {
                    if limit.is_some() {
                        return None;
                    }
                    limit = Some(parse_page_limit(value)?);
                }
                _ => return None,
            }
        }
    }

    Some(BoxPaymentsQuery {
        state,
        user_id,
        before_id,
        limit: limit.unwrap_or(DEFAULT_PAGE_LIMIT),
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxPaymentsListResponse {
    status: &'static str,
    payments: Vec<BoxPaymentDto>,
    next_before_id: Option<i64>,
}

async fn handle_list_payments(state: &HttpState, query: Option<&str>) -> Response<Full<Bytes>> {
    let Some(parsed) = parse_box_payments_query(query) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Invalid query parameters for Lightning Box payments list.",
            None,
        );
    };

    let page = match state
        .db
        .call(move |conn| {
            Ok(store::list_payments(
                conn,
                parsed.state,
                parsed.user_id,
                parsed.before_id,
                parsed.limit,
            )?)
        })
        .await
    {
        Ok(p) => p,
        Err(err) => {
            log::error!("failed to list Lightning Box payments: {err}");
            return internal_error_response();
        }
    };

    json_response(
        StatusCode::OK,
        &BoxPaymentsListResponse {
            status: "OK",
            payments: page.payments.into_iter().map(BoxPaymentDto::from).collect(),
            next_before_id: page.next_before_id,
        },
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct BoxWithdrawalsQuery {
    state: Option<BoxWithdrawalState>,
    user_id: Option<i64>,
    before_id: Option<i64>,
    limit: usize,
}

fn parse_box_withdrawals_query(query: Option<&str>) -> Option<BoxWithdrawalsQuery> {
    let mut state: Option<BoxWithdrawalState> = None;
    let mut user_id: Option<i64> = None;
    let mut before_id: Option<i64> = None;
    let mut limit: Option<usize> = None;

    if let Some(q) = query
        && !q.is_empty()
    {
        for pair in q.split('&') {
            let (name, value) = pair.split_once('=')?;
            if value.is_empty() {
                return None;
            }
            match name {
                "state" => {
                    if state.is_some() {
                        return None;
                    }
                    state = Some(BoxWithdrawalState::parse(value)?);
                }
                "userId" => {
                    if user_id.is_some() {
                        return None;
                    }
                    user_id = Some(parse_positive_i64(value)?);
                }
                "beforeId" => {
                    if before_id.is_some() {
                        return None;
                    }
                    before_id = Some(parse_positive_i64(value)?);
                }
                "limit" => {
                    if limit.is_some() {
                        return None;
                    }
                    limit = Some(parse_page_limit(value)?);
                }
                _ => return None,
            }
        }
    }

    Some(BoxWithdrawalsQuery {
        state,
        user_id,
        before_id,
        limit: limit.unwrap_or(DEFAULT_PAGE_LIMIT),
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxWithdrawalsListResponse {
    status: &'static str,
    withdrawals: Vec<BoxWithdrawalDto>,
    next_before_id: Option<i64>,
}

async fn handle_list_withdrawals(state: &HttpState, query: Option<&str>) -> Response<Full<Bytes>> {
    let Some(parsed) = parse_box_withdrawals_query(query) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Invalid query parameters for Lightning Box withdrawals list.",
            None,
        );
    };

    let page = match state
        .db
        .call(move |conn| {
            Ok(store::list_withdrawals(
                conn,
                parsed.state,
                parsed.user_id,
                parsed.before_id,
                parsed.limit,
            )?)
        })
        .await
    {
        Ok(p) => p,
        Err(err) => {
            log::error!("failed to list Lightning Box withdrawals: {err}");
            return internal_error_response();
        }
    };

    json_response(
        StatusCode::OK,
        &BoxWithdrawalsListResponse {
            status: "OK",
            withdrawals: page
                .withdrawals
                .into_iter()
                .map(BoxWithdrawalDto::from)
                .collect(),
            next_before_id: page.next_before_id,
        },
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxActionsListResponse {
    status: &'static str,
    actions: Vec<BoxAdminActionDto>,
    next_before_id: Option<i64>,
}

async fn handle_list_box_actions(state: &HttpState, query: Option<&str>) -> Response<Full<Bytes>> {
    let Some(parsed) = parse_actions_query(query) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Invalid query parameters for Lightning Box actions list.",
            None,
        );
    };

    let page = match state
        .db
        .call(move |conn| {
            Ok(store::list_box_admin_actions(
                conn,
                parsed.before_id,
                parsed.limit,
            )?)
        })
        .await
    {
        Ok(p) => p,
        Err(err) => {
            log::error!("failed to list Lightning Box admin actions: {err}");
            return internal_error_response();
        }
    };

    json_response(
        StatusCode::OK,
        &BoxActionsListResponse {
            status: "OK",
            actions: page
                .actions
                .into_iter()
                .map(BoxAdminActionDto::from)
                .collect(),
            next_before_id: page.next_before_id,
        },
    )
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxDailyPaymentsDto {
    count: u64,
    credited_msat: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxDailyWithdrawalsDto {
    count: u64,
    amount_msat: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxDailyStatsDayDto {
    day_start_unix: i64,
    users_registered: u64,
    payments_credited: BoxDailyPaymentsDto,
    withdrawals_paid: BoxDailyWithdrawalsDto,
}

impl From<BoxDailyStatsDay> for BoxDailyStatsDayDto {
    fn from(d: BoxDailyStatsDay) -> Self {
        Self {
            day_start_unix: d.day_start_unix,
            users_registered: d.users_registered,
            payments_credited: BoxDailyPaymentsDto {
                count: d.payments_credited.count,
                credited_msat: d.payments_credited.credited_msat,
            },
            withdrawals_paid: BoxDailyWithdrawalsDto {
                count: d.withdrawals_paid.count,
                amount_msat: d.withdrawals_paid.amount_msat,
            },
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BoxDailyStatsResponse {
    status: &'static str,
    days: u32,
    generated_at: i64,
    daily: Vec<BoxDailyStatsDayDto>,
}

async fn load_box_daily_stats(state: &HttpState, days: u32) -> Result<BoxDailyStats, ()> {
    state
        .admin_box_daily_stats_cache
        .get_or_load(days, || async {
            state
                .db
                .call(move |conn| {
                    Ok(store::get_box_daily_stats(
                        conn,
                        days,
                        time::unix_now_secs(),
                    )?)
                })
                .await
                .map_err(|err| {
                    log::error!("failed to load Lightning Box daily stats days={days}: {err}");
                })
        })
        .await
}

async fn handle_box_daily_stats(state: &HttpState, query: Option<&str>) -> Response<Full<Bytes>> {
    let Some(days) = parse_daily_stats_query(query) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Query parameter days must be an integer between 1 and 90.",
            None,
        );
    };

    let Ok(mut stats) = load_box_daily_stats(state, days).await else {
        return internal_error_response();
    };
    // Evict a cached entry generated before the UTC day rolled over, matching LSP daily stats.
    let today = time::unix_now_secs().div_euclid(BOX_SECS_PER_DAY);
    let is_stale = |s: &BoxDailyStats| s.generated_at.div_euclid(BOX_SECS_PER_DAY) != today;
    if is_stale(&stats) {
        state.admin_box_daily_stats_cache.evict_if(&days, is_stale);
        let Ok(fresh) = load_box_daily_stats(state, days).await else {
            return internal_error_response();
        };
        stats = fresh;
    }

    json_response(
        StatusCode::OK,
        &BoxDailyStatsResponse {
            status: "OK",
            days: stats.days,
            generated_at: stats.generated_at,
            daily: stats
                .daily
                .into_iter()
                .map(BoxDailyStatsDayDto::from)
                .collect(),
        },
    )
}

// --- Write handlers ---

fn parse_optional_note(raw: Option<&str>) -> Result<Option<String>, Response<Full<Bytes>>> {
    validate_optional_action_note(raw)
        .map(|trimmed| trimmed.map(str::to_string))
        .map_err(|_| {
            error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                "Note must be at most 500 bytes and contain no control characters.",
                None,
            )
        })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SetBoxPausedBody {
    paused: bool,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SetBoxPausedResponse {
    status: &'static str,
    paused: bool,
    changed: bool,
    action: Option<BoxAdminActionDto>,
}

async fn handle_set_paused(
    state: &HttpState,
    lb: &LightningBoxRuntime,
    auth: &AuthenticatedAdmin,
    body: &[u8],
) -> Response<Full<Bytes>> {
    let parsed: SetBoxPausedBody = match parse_json_object(body) {
        Ok(v) => v,
        Err(()) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                "Request body must be a JSON object with a boolean paused field and optional note.",
                None,
            );
        }
    };
    let note = match parse_optional_note(parsed.note.as_deref()) {
        Ok(n) => n,
        Err(resp) => return resp,
    };

    let admin_pubkey = auth.session.pubkey.clone();
    let paused = parsed.paused;
    match run_box_admin_action(
        state,
        lb,
        auth,
        move |tx, session, now| {
            Ok(store::set_paused_in_tx(
                tx,
                &session.pubkey,
                &session.name,
                paused,
                note.as_deref(),
                now,
            )?)
        },
        move |outcome: &SetBoxPauseOutcome| {
            if !outcome.changed {
                return None;
            }
            log::info!(
                "lightning box {} by={}",
                if outcome.paused { "paused" } else { "resumed" },
                admin_pubkey,
            );
            Some(BoxAdminActionEffects {
                set_paused: Some(outcome.paused),
                ..Default::default()
            })
        },
    )
    .await
    {
        Ok(AdminWriteOutcome::Unauthorized) => unauthorized_response(),
        Ok(AdminWriteOutcome::Done(outcome)) => json_response(
            StatusCode::OK,
            &SetBoxPausedResponse {
                status: "OK",
                paused: outcome.paused,
                changed: outcome.changed,
                action: outcome.action.map(BoxAdminActionDto::from),
            },
        ),
        Err(err) => {
            log::error!("failed to update Lightning Box pause flag: {err}");
            internal_error_response()
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SetBoxWithdrawalsPausedResponse {
    status: &'static str,
    withdrawals_enabled: bool,
    withdrawals_paused: bool,
    changed: bool,
    action: Option<BoxAdminActionDto>,
}

async fn handle_set_withdrawals_paused(
    state: &HttpState,
    lb: &LightningBoxRuntime,
    auth: &AuthenticatedAdmin,
    body: &[u8],
) -> Response<Full<Bytes>> {
    let parsed: SetBoxPausedBody = match parse_json_object(body) {
        Ok(v) => v,
        Err(()) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                "Request body must be a JSON object with a boolean paused field and optional note.",
                None,
            );
        }
    };
    let note = match parse_optional_note(parsed.note.as_deref()) {
        Ok(n) => n,
        Err(resp) => return resp,
    };

    let config_enabled = lb.switch.withdrawals_config_enabled();
    let admin_pubkey = auth.session.pubkey.clone();
    let paused = parsed.paused;
    match run_box_admin_action(
        state,
        lb,
        auth,
        move |tx, session, now| {
            Ok(store::set_withdrawals_paused_in_tx(
                tx,
                &session.pubkey,
                &session.name,
                paused,
                note.as_deref(),
                now,
            )?)
        },
        move |outcome: &SetBoxPauseOutcome| {
            if !outcome.changed {
                return None;
            }
            log::info!(
                "lightning box withdrawals {} by={} (config_enabled={})",
                if outcome.paused { "paused" } else { "resumed" },
                admin_pubkey,
                config_enabled,
            );
            Some(BoxAdminActionEffects {
                set_withdrawals_paused: Some(outcome.paused),
                ..Default::default()
            })
        },
    )
    .await
    {
        Ok(AdminWriteOutcome::Unauthorized) => unauthorized_response(),
        Ok(AdminWriteOutcome::Done(outcome)) => json_response(
            StatusCode::OK,
            &SetBoxWithdrawalsPausedResponse {
                status: "OK",
                withdrawals_enabled: config_enabled,
                withdrawals_paused: outcome.paused,
                changed: outcome.changed,
                action: outcome.action.map(BoxAdminActionDto::from),
            },
        ),
        Err(err) => {
            log::error!("failed to update Lightning Box withdrawals pause flag: {err}");
            internal_error_response()
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct OptionalNoteBody {
    #[serde(default)]
    note: Option<String>,
}

fn parse_optional_note_body(body: &[u8]) -> Result<Option<String>, Response<Full<Bytes>>> {
    let parsed: OptionalNoteBody = parse_json_object(body).map_err(|()| {
        error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Request body must be a JSON object with an optional note field.",
            None,
        )
    })?;
    parse_optional_note(parsed.note.as_deref())
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SetUserBlockedResponse {
    status: &'static str,
    user: BoxUserDto,
    changed: bool,
    action: Option<BoxAdminActionDto>,
}

async fn handle_set_user_blocked(
    state: &HttpState,
    lb: &LightningBoxRuntime,
    auth: &AuthenticatedAdmin,
    id_str: &str,
    blocked: bool,
    body: &[u8],
) -> Response<Full<Bytes>> {
    let Some(user_id) = parse_positive_i64(id_str) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "User id must be a positive integer.",
            None,
        );
    };
    let note = match parse_optional_note_body(body) {
        Ok(n) => n,
        Err(resp) => return resp,
    };

    let admin_pubkey = auth.session.pubkey.clone();
    match run_box_admin_action(
        state,
        lb,
        auth,
        move |tx, session, now| {
            Ok(store::set_user_blocked_in_tx(
                tx,
                &session.pubkey,
                &session.name,
                user_id,
                blocked,
                note.as_deref(),
                now,
            )?)
        },
        move |outcome: &SetUserBlockedOutcome| {
            let SetUserBlockedOutcome::Updated {
                user,
                changed: true,
                ..
            } = outcome
            else {
                return None;
            };
            log::info!(
                "lightning box user {} user_id={} alias={} pubkey={} by={}",
                if blocked { "blocked" } else { "unblocked" },
                user.id,
                user.alias,
                user.pubkey,
                admin_pubkey,
            );
            Some(BoxAdminActionEffects {
                close_user: blocked.then(|| (user.pubkey.clone(), CloseReason::Blocked)),
                invalidate_box_overview: true,
                ..Default::default()
            })
        },
    )
    .await
    {
        Ok(AdminWriteOutcome::Unauthorized) => unauthorized_response(),
        Ok(AdminWriteOutcome::Done(SetUserBlockedOutcome::Updated {
            user,
            balance_msat,
            changed,
            action,
        })) => json_response(
            StatusCode::OK,
            &SetUserBlockedResponse {
                status: "OK",
                user: BoxUserDto::from_parts(*user, balance_msat, &lb.hub),
                changed,
                action: action.map(|a| BoxAdminActionDto::from(*a)),
            },
        ),
        Ok(AdminWriteOutcome::Done(SetUserBlockedOutcome::NotFound)) => {
            error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "User not found.", None)
        }
        Err(err) => {
            log::error!(
                "failed to {} Lightning Box user_id={user_id}: {err}",
                if blocked { "block" } else { "unblock" }
            );
            internal_error_response()
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RemoveUserResponse {
    status: &'static str,
    user_id: i64,
    alias: String,
    pubkey: String,
    action: BoxAdminActionDto,
}

async fn handle_remove_user(
    state: &HttpState,
    lb: &LightningBoxRuntime,
    auth: &AuthenticatedAdmin,
    id_str: &str,
    body: &[u8],
) -> Response<Full<Bytes>> {
    let Some(user_id) = parse_positive_i64(id_str) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "User id must be a positive integer.",
            None,
        );
    };
    let note = match parse_optional_note_body(body) {
        Ok(n) => n,
        Err(resp) => return resp,
    };

    let admin_pubkey = auth.session.pubkey.clone();
    match run_box_admin_action(
        state,
        lb,
        auth,
        move |tx, session, now| {
            Ok(store::remove_user_in_tx(
                tx,
                &session.pubkey,
                &session.name,
                user_id,
                note.as_deref(),
                now,
            )?)
        },
        move |outcome: &RemoveUserOutcome| {
            let RemoveUserOutcome::Removed { user, .. } = outcome else {
                return None;
            };
            log::info!(
                "lightning box user removed user_id={} alias={} pubkey={} by={}",
                user.id,
                user.alias,
                user.pubkey,
                admin_pubkey,
            );
            Some(BoxAdminActionEffects {
                close_user: Some((user.pubkey.clone(), CloseReason::Removed)),
                invalidate_box_overview: true,
                ..Default::default()
            })
        },
    )
    .await
    {
        Ok(AdminWriteOutcome::Unauthorized) => unauthorized_response(),
        Ok(AdminWriteOutcome::Done(RemoveUserOutcome::Removed { user, action })) => json_response(
            StatusCode::OK,
            &RemoveUserResponse {
                status: "OK",
                user_id: user.id,
                alias: user.alias,
                pubkey: user.pubkey,
                action: BoxAdminActionDto::from(*action),
            },
        ),
        Ok(AdminWriteOutcome::Done(RemoveUserOutcome::NotFound)) => {
            error_response(StatusCode::NOT_FOUND, "NOT_FOUND", "User not found.", None)
        }
        Ok(AdminWriteOutcome::Done(RemoveUserOutcome::HasPaymentsOrWithdrawals)) => error_response(
            StatusCode::CONFLICT,
            "USER_HAS_RECORDS",
            "User has custodial payments or withdrawals on record and cannot be removed.",
            None,
        ),
        Err(err) => {
            log::error!("failed to remove Lightning Box user_id={user_id}: {err}");
            internal_error_response()
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreditPaymentBody {
    amount_msat: i64,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CreditPaymentResponse {
    status: &'static str,
    payment: BoxPaymentDto,
    balance_msat: i64,
    action: BoxAdminActionDto,
}

async fn handle_credit_payment(
    state: &HttpState,
    lb: &LightningBoxRuntime,
    auth: &AuthenticatedAdmin,
    id_str: &str,
    body: &[u8],
) -> Response<Full<Bytes>> {
    let Some(payment_id) = parse_positive_i64(id_str) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Payment id must be a positive integer.",
            None,
        );
    };
    let parsed: CreditPaymentBody = match parse_json_object(body) {
        Ok(v) => v,
        Err(()) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                "Request body must be a JSON object with an integer amountMsat field and optional note.",
                None,
            );
        }
    };
    if parsed.amount_msat < 0 {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "amountMsat must be a non-negative integer.",
            None,
        );
    }
    let note = match parse_optional_note(parsed.note.as_deref()) {
        Ok(n) => n,
        Err(resp) => return resp,
    };

    let amount_msat = parsed.amount_msat;
    let admin_pubkey = auth.session.pubkey.clone();
    match run_box_admin_action(
        state,
        lb,
        auth,
        move |tx, session, now| {
            Ok(store::credit_payment_in_tx(
                tx,
                &session.pubkey,
                &session.name,
                payment_id,
                amount_msat,
                note.as_deref(),
                now,
            )?)
        },
        move |outcome: &CreditPaymentOutcome| {
            let CreditPaymentOutcome::Credited {
                payment,
                user_pubkey,
                new_balance_msat,
                ..
            } = outcome
            else {
                return None;
            };
            log::info!(
                "admin credited box_payment_id={} user_id={} amount_msat={} new_balance_msat={} by={}",
                payment.id,
                payment.user_id,
                amount_msat,
                new_balance_msat,
                admin_pubkey,
            );
            Some(BoxAdminActionEffects {
                send_balance: Some((user_pubkey.clone(), *new_balance_msat)),
                invalidate_box_overview: true,
                ..Default::default()
            })
        },
    )
    .await
    {
        Ok(AdminWriteOutcome::Unauthorized) => unauthorized_response(),
        Ok(AdminWriteOutcome::Done(CreditPaymentOutcome::Credited {
            payment,
            action,
            new_balance_msat,
            ..
        })) => json_response(
            StatusCode::OK,
            &CreditPaymentResponse {
                status: "OK",
                payment: BoxPaymentDto::from_payment(*payment, None),
                balance_msat: new_balance_msat,
                action: BoxAdminActionDto::from(*action),
            },
        ),
        Ok(AdminWriteOutcome::Done(CreditPaymentOutcome::NotFound)) => error_response(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            "Payment not found.",
            None,
        ),
        Ok(AdminWriteOutcome::Done(CreditPaymentOutcome::NotInReview { state })) => {
            let reason = format!(
                "Payment is in state {state}; only payments in review can be credited by an admin."
            );
            error_response(StatusCode::CONFLICT, "PAYMENT_NOT_IN_REVIEW", &reason, None)
        }
        Ok(AdminWriteOutcome::Done(CreditPaymentOutcome::PendingPaymentParts)) => error_response(
            StatusCode::CONFLICT,
            "PENDING_PAYMENT_PARTS",
            "Payment still has pending payment parts.",
            None,
        ),
        Ok(AdminWriteOutcome::Done(CreditPaymentOutcome::AmountExceedsSettled {
            amount_msat,
            settled_msat,
        })) => {
            let reason = format!(
                "Credit amount ({amount_msat} msat) exceeds settled payment parts ({settled_msat} msat)."
            );
            error_response(
                StatusCode::CONFLICT,
                "CREDIT_AMOUNT_EXCEEDS_SETTLED",
                &reason,
                None,
            )
        }
        Err(err) => {
            log::error!("failed to credit box_payment_id={payment_id}: {err}");
            internal_error_response()
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FailWithdrawalBody {
    lnd_restarted: bool,
    payment_history_intact: bool,
    #[serde(default)]
    note: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FailWithdrawalResponse {
    status: &'static str,
    withdrawal: BoxWithdrawalDto,
    balance_msat: i64,
    action: BoxAdminActionDto,
}

fn withdrawal_not_unknown_response(state: BoxWithdrawalState) -> Response<Full<Bytes>> {
    let reason = format!(
        "Withdrawal is in state {state}; only withdrawals in unknown state can be failed by an admin."
    );
    error_response(
        StatusCode::CONFLICT,
        "WITHDRAWAL_NOT_UNKNOWN",
        &reason,
        None,
    )
}

fn withdrawal_not_expired_long_enough_response(eligible_at: i64) -> Response<Full<Bytes>> {
    let reason = format!(
        "Withdrawal invoice must have been expired for at least 10 minutes before it can be failed (eligible at Unix timestamp {eligible_at})."
    );
    error_response(
        StatusCode::CONFLICT,
        "WITHDRAWAL_NOT_EXPIRED_LONG_ENOUGH",
        &reason,
        None,
    )
}

async fn handle_fail_withdrawal(
    state: &HttpState,
    lb: &LightningBoxRuntime,
    auth: &AuthenticatedAdmin,
    id_str: &str,
    body: &[u8],
) -> Response<Full<Bytes>> {
    let Some(withdrawal_id) = parse_positive_i64(id_str) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Withdrawal id must be a positive integer.",
            None,
        );
    };
    let parsed: FailWithdrawalBody = match parse_json_object(body) {
        Ok(v) => v,
        Err(()) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                "INVALID_REQUEST",
                "Request body must be a JSON object with boolean lndRestarted and paymentHistoryIntact fields and optional note.",
                None,
            );
        }
    };
    let note = match parse_optional_note(parsed.note.as_deref()) {
        Ok(n) => n,
        Err(resp) => return resp,
    };

    // 1. Both admin statements must be true before anything else is looked at.
    if !parsed.lnd_restarted || !parsed.payment_history_intact {
        return error_response(
            StatusCode::BAD_REQUEST,
            "INVALID_REQUEST",
            "Both lndRestarted and paymentHistoryIntact must be true.",
            None,
        );
    }

    // 2. Check the stored row is `unknown` and expired for at least 10 minutes before asking lnd.
    let withdrawal = match state
        .db
        .call(move |conn| Ok(store::get_withdrawal(conn, withdrawal_id)?))
        .await
    {
        Ok(Some(w)) => w,
        Ok(None) => {
            return error_response(
                StatusCode::NOT_FOUND,
                "NOT_FOUND",
                "Withdrawal not found.",
                None,
            );
        }
        Err(err) => {
            log::error!("failed to load box_withdrawal_id={withdrawal_id} before fail: {err}");
            return internal_error_response();
        }
    };

    if withdrawal.state != BoxWithdrawalState::Unknown {
        return withdrawal_not_unknown_response(withdrawal.state);
    }
    let Some(eligible_at) = withdrawal
        .expires_at
        .checked_add(ADMIN_FAIL_WITHDRAWAL_EXPIRY_GRACE_SECS)
    else {
        log::error!("overflow computing eligible_at for box_withdrawal_id={withdrawal_id}");
        return internal_error_response();
    };
    if time::unix_now_secs() < eligible_at {
        return withdrawal_not_expired_long_enough_response(eligible_at);
    }

    // 3. Ask lnd via TrackPaymentV2 within ADMIN_LND_CHECK_TIMEOUT; only `NotFound` proceeds.
    let payment_hash: [u8; 32] = match hex::decode(&withdrawal.payment_hash)
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
    {
        Some(h) => h,
        None => {
            log::error!("corrupt payment_hash on box_withdrawal_id={withdrawal_id}");
            return internal_error_response();
        }
    };

    match tokio::time::timeout(
        ADMIN_LND_CHECK_TIMEOUT,
        state.lnd.track_payment_once(&payment_hash),
    )
    .await
    {
        Ok(LndWithdrawalReport::NotFound) => {}
        Ok(LndWithdrawalReport::Payment(p)) => {
            log::warn!(
                "admin fail of box_withdrawal_id={withdrawal_id} refused: lnd has payment status={:?}",
                p.status
            );
            return error_response(
                StatusCode::CONFLICT,
                "LND_HAS_PAYMENT",
                "lnd has a payment on record for this payment hash; the payout worker handles it. Nothing was recorded.",
                None,
            );
        }
        Ok(LndWithdrawalReport::NoAnswer) => {
            log::warn!(
                "admin fail of box_withdrawal_id={withdrawal_id} refused: lnd TrackPaymentV2 gave no usable answer"
            );
            return lnd_unavailable_response(
                "lnd could not be asked about this withdrawal's payment. Nothing was recorded; try again.",
            );
        }
        Err(_) => {
            log::warn!(
                "admin fail of box_withdrawal_id={withdrawal_id} refused: lnd TrackPaymentV2 timed out"
            );
            return lnd_unavailable_response(
                "lnd could not be asked about this withdrawal's payment. Nothing was recorded; try again.",
            );
        }
    }

    // 4. Re-check state and expiry inside the authenticated write transaction, write the
    //    action row first, then fail the withdrawal, and push the new balance after commit.
    let admin_pubkey = auth.session.pubkey.clone();
    match run_box_admin_action(
        state,
        lb,
        auth,
        move |tx, session, now| {
            Ok(store::fail_withdrawal_in_tx(
                tx,
                &session.pubkey,
                &session.name,
                withdrawal_id,
                note.as_deref(),
                now,
            )?)
        },
        move |outcome: &FailWithdrawalOutcome| {
            let FailWithdrawalOutcome::Failed {
                withdrawal,
                user_pubkey,
                new_balance_msat,
                ..
            } = outcome
            else {
                return None;
            };
            log::info!(
                "admin failed box_withdrawal_id={} user_id={} amount_msat={} new_balance_msat={} by={}",
                withdrawal.id,
                withdrawal.user_id,
                withdrawal.amount_msat,
                new_balance_msat,
                admin_pubkey,
            );
            Some(BoxAdminActionEffects {
                send_balance: Some((user_pubkey.clone(), *new_balance_msat)),
                invalidate_box_overview: true,
                ..Default::default()
            })
        },
    )
    .await
    {
        Ok(AdminWriteOutcome::Unauthorized) => unauthorized_response(),
        Ok(AdminWriteOutcome::Done(FailWithdrawalOutcome::Failed {
            withdrawal,
            action,
            new_balance_msat,
            ..
        })) => json_response(
            StatusCode::OK,
            &FailWithdrawalResponse {
                status: "OK",
                withdrawal: BoxWithdrawalDto::from(*withdrawal),
                balance_msat: new_balance_msat,
                action: BoxAdminActionDto::from(*action),
            },
        ),
        Ok(AdminWriteOutcome::Done(FailWithdrawalOutcome::NotFound)) => error_response(
            StatusCode::NOT_FOUND,
            "NOT_FOUND",
            "Withdrawal not found.",
            None,
        ),
        Ok(AdminWriteOutcome::Done(FailWithdrawalOutcome::NotUnknown { state })) => {
            withdrawal_not_unknown_response(state)
        }
        Ok(AdminWriteOutcome::Done(FailWithdrawalOutcome::NotExpiredLongEnough { eligible_at })) => {
            withdrawal_not_expired_long_enough_response(eligible_at)
        }
        Err(err) => {
            log::error!("failed to record admin failure for box_withdrawal_id={withdrawal_id}: {err}");
            internal_error_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn box_users_query_parser_rules() {
        let valid_pk = format!("02{}", "a".repeat(64));

        assert_eq!(
            parse_box_users_query(None),
            Some(BoxUsersQuery {
                filter: None,
                before_id: None,
                limit: DEFAULT_PAGE_LIMIT,
            })
        );
        assert_eq!(
            parse_box_users_query(Some("q=Alice1&limit=10")),
            Some(BoxUsersQuery {
                filter: Some(OwnedBoxUserFilter::AliasPrefix("alice1".to_string())),
                before_id: None,
                limit: 10,
            })
        );
        assert_eq!(
            parse_box_users_query(Some(&format!("q={valid_pk}&limit=100"))),
            Some(BoxUsersQuery {
                filter: Some(OwnedBoxUserFilter::ExactPubkey(valid_pk)),
                before_id: None,
                limit: 100,
            })
        );

        let too_long_alias = "a".repeat(MAX_ALIAS_LEN + 1);
        let upper_pk = format!("02{}", "A".repeat(64));
        for bad in [
            "q=",
            "q=al%25",
            "q=al_ice",
            "q=alice@test",
            &format!("q={too_long_alias}"),
            &format!("q={upper_pk}"),
            "q=alice&q=bob",
            "q=alice&beforeId=42",
            "beforeId=0",
            "limit=0",
            "limit=101",
            "unknown=1",
        ] {
            assert_eq!(
                parse_box_users_query(Some(bad)),
                None,
                "expected bad users query {bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn box_payments_and_withdrawals_query_parsers() {
        assert_eq!(
            parse_box_payments_query(Some("state=review&userId=7&beforeId=99&limit=25")),
            Some(BoxPaymentsQuery {
                state: Some(BoxPaymentState::Review),
                user_id: Some(7),
                before_id: Some(99),
                limit: 25,
            })
        );
        for bad in [
            "state=bogus",
            "state=review&state=settled",
            "userId=0",
            "userId=-1",
            "userId=1&userId=2",
            "beforeId=abc",
            "limit=101",
            "extra=1",
        ] {
            assert_eq!(
                parse_box_payments_query(Some(bad)),
                None,
                "payments {bad:?}"
            );
        }

        assert_eq!(
            parse_box_withdrawals_query(Some("state=unknown&userId=3&beforeId=50&limit=1")),
            Some(BoxWithdrawalsQuery {
                state: Some(BoxWithdrawalState::Unknown),
                user_id: Some(3),
                before_id: Some(50),
                limit: 1,
            })
        );
        for bad in [
            "state=review",
            "state=paid&state=failed",
            "userId=0",
            "beforeId=0",
            "limit=0",
            "q=alice",
        ] {
            assert_eq!(
                parse_box_withdrawals_query(Some(bad)),
                None,
                "withdrawals {bad:?}"
            );
        }
    }

    #[test]
    fn box_withdrawal_dto_never_exposes_payment_request() {
        let w = BoxWithdrawal {
            id: 9,
            user_id: 7,
            payment_hash: "a".repeat(64),
            payment_request: "lnbc250n1secretpaymentrequest".to_string(),
            amount_msat: 25_000,
            state: BoxWithdrawalState::Unknown,
            failure: None,
            lnd_failure_reason: None,
            expires_at: 1_731_629_400,
            unknown_since: Some(1_731_628_890),
            created_at: 1_731_628_800,
            updated_at: 1_731_628_890,
        };
        let serialized = match serde_json::to_string(&BoxWithdrawalDto::from(w)) {
            Ok(s) => s,
            Err(err) => panic!("serialize withdrawal dto: {err}"),
        };
        assert!(!serialized.contains("paymentRequest"));
        assert!(!serialized.contains("payment_request"));
        assert!(!serialized.contains("lnbc250n1"));
    }
}
