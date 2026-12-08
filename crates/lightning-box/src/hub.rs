use std::collections::HashMap;
use std::fmt;
use std::hash::Hash;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, oneshot};

use crate::protocol::{
    ServerMessage, ValidatedInvoiceResponse, ValidatedPayResponse, WalletMessage,
};

/// Maximum number of concurrent not-yet-authenticated WebSocket connections.
pub const MAX_UNAUTHENTICATED_CONNECTIONS: usize = 256;

/// Maximum number of not-yet-authenticated WebSocket connections per client key.
pub const MAX_UNAUTHENTICATED_PER_CLIENT: usize = 4;

/// Maximum number of outbound messages queued to be written to one connection.
pub const OUTBOUND_QUEUE_CAPACITY: usize = 32;

/// Maximum number of LNURL-pay questions waiting on one connected wallet at once.
pub const MAX_PENDING_QUESTIONS_PER_WALLET: usize = 16;

/// Unique identifier for one authenticated wallet connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ConnectionId(u64);

/// Why the hub asked a connection to close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseReason {
    Replaced,
    Paused,
    Blocked,
    Removed,
    QueueFull,
    Shutdown,
}

/// Failure acquiring a not-yet-authenticated connection place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AcquireUnauthError {
    PerClientLimit,
    TotalLimit,
    ShuttingDown,
}

/// Failure promoting an unauthenticated connection to an authenticated one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthenticateError {
    MaxConnectionsReached,
    ShuttingDown,
}

/// Result of attempting to forward a payer's LNURL-pay question to a wallet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForwardError {
    WalletOffline,
    TooManyPendingQuestions,
    WalletRefused(String),
    Disconnected,
}

impl fmt::Display for ForwardError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WalletOffline => write!(f, "wallet is offline"),
            Self::TooManyPendingQuestions => write!(f, "too many pending questions for wallet"),
            Self::WalletRefused(reason) => write!(f, "wallet refused request: {reason}"),
            Self::Disconnected => write!(f, "wallet disconnected before answering"),
        }
    }
}

impl std::error::Error for ForwardError {}

/// Outcome of delivering a validated [`WalletMessage`] to the hub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliverOutcome {
    Delivered,
    UnknownId { id: u64 },
    WrongKind { id: u64 },
    DroppedStaleConnection,
}

/// Snapshot of forwarding counters since start-up (read by the admin overview in a later milestone).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HubCountersSnapshot {
    pub answered: u64,
    pub refused_by_wallet: u64,
    pub timed_out: u64,
    pub wallet_offline: u64,
}

#[derive(Default)]
struct HubCounters {
    answered: AtomicU64,
    refused_by_wallet: AtomicU64,
    timed_out: AtomicU64,
    wallet_offline: AtomicU64,
}

enum PendingQuestion {
    Pay(oneshot::Sender<Result<ValidatedPayResponse, ForwardError>>),
    Invoice(oneshot::Sender<Result<ValidatedInvoiceResponse, ForwardError>>),
}

impl PendingQuestion {
    fn fail(self, err: ForwardError) {
        match self {
            Self::Pay(tx) => {
                let _ = tx.send(Err(err));
            }
            Self::Invoice(tx) => {
                let _ = tx.send(Err(err));
            }
        }
    }
}

struct AuthenticatedEntry {
    conn_id: ConnectionId,
    tx: mpsc::Sender<ServerMessage>,
    close_tx: Option<oneshot::Sender<CloseReason>>,
    next_question_id: u64,
    pending: HashMap<u64, PendingQuestion>,
}

impl AuthenticatedEntry {
    fn close_and_fail_pending(mut self, reason: CloseReason) {
        if let Some(tx) = self.close_tx.take() {
            let _ = tx.send(reason);
        }
        for (_, question) in self.pending.drain() {
            question.fail(ForwardError::Disconnected);
        }
    }

    fn fail_pending_only(mut self) {
        for (_, question) in self.pending.drain() {
            question.fail(ForwardError::Disconnected);
        }
    }
}

struct HubState<K> {
    shutting_down: bool,
    next_unauth_id: u64,
    next_conn_id: u64,
    unauth_total: usize,
    unauth_per_client: HashMap<K, usize>,
    unauth_closers: HashMap<u64, oneshot::Sender<CloseReason>>,
    authenticated: HashMap<String, AuthenticatedEntry>,
}

struct HubInner<K> {
    max_connections: usize,
    max_unauthenticated: usize,
    max_unauthenticated_per_client: usize,
    state: Mutex<HubState<K>>,
    counters: HubCounters,
}

/// Shared registry of connected Lightning Box wallets and in-flight LNURL-pay questions.
///
/// Cheap to clone (`Arc` wrapper). All lock acquisitions are synchronous (`std::sync::Mutex`)
/// and never held across `.await`.
pub struct Hub<K: Eq + Hash + Clone> {
    inner: Arc<HubInner<K>>,
}

impl<K: Eq + Hash + Clone> Clone for Hub<K> {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

impl<K: Eq + Hash + Clone> fmt::Debug for Hub<K> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Hub")
            .field("max_connections", &self.inner.max_connections)
            .field("connected", &self.connected_count())
            .field("unauthenticated", &self.unauthenticated_count())
            .finish()
    }
}

impl<K: Eq + Hash + Clone> Hub<K> {
    /// Creates a new hub enforcing `max_connections` authenticated wallets and the design's
    /// default unauthenticated limits (256 total, 4 per client key).
    pub fn new(max_connections: usize) -> Self {
        Self::with_limits(
            max_connections,
            MAX_UNAUTHENTICATED_CONNECTIONS,
            MAX_UNAUTHENTICATED_PER_CLIENT,
        )
    }

    fn with_limits(
        max_connections: usize,
        max_unauthenticated: usize,
        max_unauthenticated_per_client: usize,
    ) -> Self {
        Self {
            inner: Arc::new(HubInner {
                max_connections,
                max_unauthenticated,
                max_unauthenticated_per_client,
                state: Mutex::new(HubState {
                    shutting_down: false,
                    next_unauth_id: 1,
                    next_conn_id: 1,
                    unauth_total: 0,
                    unauth_per_client: HashMap::new(),
                    unauth_closers: HashMap::new(),
                    authenticated: HashMap::new(),
                }),
                counters: HubCounters::default(),
            }),
        }
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, HubState<K>> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Reserves one not-yet-authenticated connection place for `client_key`.
    ///
    /// Dropping the returned [`UnauthSlot`] releases the place automatically unless it was
    /// promoted via [`Hub::authenticate`].
    pub fn acquire_unauthenticated(
        &self,
        client_key: K,
    ) -> Result<UnauthSlot<K>, AcquireUnauthError> {
        let mut state = self.lock_state();
        if state.shutting_down {
            return Err(AcquireUnauthError::ShuttingDown);
        }
        let client_count = state
            .unauth_per_client
            .get(&client_key)
            .copied()
            .unwrap_or(0);
        if client_count >= self.inner.max_unauthenticated_per_client {
            return Err(AcquireUnauthError::PerClientLimit);
        }
        if state.unauth_total >= self.inner.max_unauthenticated {
            return Err(AcquireUnauthError::TotalLimit);
        }

        let unauth_id = state.next_unauth_id;
        state.next_unauth_id += 1;
        state.unauth_total += 1;
        state
            .unauth_per_client
            .insert(client_key.clone(), client_count + 1);
        let (close_tx, close_rx) = oneshot::channel();
        state.unauth_closers.insert(unauth_id, close_tx);

        Ok(UnauthSlot {
            hub: self.clone(),
            unauth_id,
            client_key,
            close_rx,
            released: false,
        })
    }

    fn release_unauthenticated_locked(state: &mut HubState<K>, unauth_id: u64, client_key: &K) {
        state.unauth_total = state.unauth_total.saturating_sub(1);
        state.unauth_closers.remove(&unauth_id);
        if let Some(count) = state.unauth_per_client.get_mut(client_key) {
            if *count <= 1 {
                state.unauth_per_client.remove(client_key);
            } else {
                *count -= 1;
            }
        }
    }

    fn release_unauthenticated(&self, unauth_id: u64, client_key: &K) {
        let mut state = self.lock_state();
        Self::release_unauthenticated_locked(&mut state, unauth_id, client_key);
    }

    /// Moves a connection from the unauthenticated count into the authenticated table for
    /// `pubkey`. Always releases `slot`.
    ///
    /// If `pubkey` already has an active connection, the old one is replaced: it is signalled
    /// to close and all its waiting questions fail immediately.
    pub fn authenticate(
        &self,
        mut slot: UnauthSlot<K>,
        pubkey: String,
    ) -> Result<AuthConnection<K>, AuthenticateError> {
        let mut state = self.lock_state();
        if !slot.released {
            Self::release_unauthenticated_locked(&mut state, slot.unauth_id, &slot.client_key);
            slot.released = true;
        }

        if state.shutting_down {
            return Err(AuthenticateError::ShuttingDown);
        }
        let replacing_existing = state.authenticated.contains_key(&pubkey);
        if !replacing_existing && state.authenticated.len() >= self.inner.max_connections {
            return Err(AuthenticateError::MaxConnectionsReached);
        }

        let conn_id = ConnectionId(state.next_conn_id);
        state.next_conn_id += 1;
        let (tx, rx) = mpsc::channel(OUTBOUND_QUEUE_CAPACITY);
        let (close_tx, close_rx) = oneshot::channel();
        let entry = AuthenticatedEntry {
            conn_id,
            tx,
            close_tx: Some(close_tx),
            next_question_id: 1,
            pending: HashMap::new(),
        };

        if let Some(old) = state.authenticated.insert(pubkey.clone(), entry) {
            old.close_and_fail_pending(CloseReason::Replaced);
        }

        Ok(AuthConnection {
            hub: self.clone(),
            pubkey,
            conn_id,
            rx,
            close_rx,
        })
    }

    /// Removes the connection for `pubkey` only if its [`ConnectionId`] matches `conn_id`.
    /// Fails any questions still waiting on that connection.
    pub fn remove_connection(&self, pubkey: &str, conn_id: ConnectionId) {
        let removed = {
            let mut state = self.lock_state();
            if state
                .authenticated
                .get(pubkey)
                .is_some_and(|e| e.conn_id == conn_id)
            {
                state.authenticated.remove(pubkey)
            } else {
                None
            }
        };
        if let Some(entry) = removed {
            entry.fail_pending_only();
        }
    }

    /// Closes one user's authenticated connection (for admin block/remove).
    /// Returns `true` if a connection was closed.
    pub fn close_user(&self, pubkey: &str, reason: CloseReason) -> bool {
        let removed = {
            let mut state = self.lock_state();
            state.authenticated.remove(pubkey)
        };
        if let Some(entry) = removed {
            entry.close_and_fail_pending(reason);
            true
        } else {
            false
        }
    }

    /// Closes every authenticated and not-yet-authenticated connection (for runtime pause).
    pub fn close_all(&self, reason: CloseReason) {
        let (auth_entries, unauth_closers) = {
            let mut state = self.lock_state();
            let auth: Vec<AuthenticatedEntry> =
                state.authenticated.drain().map(|(_, e)| e).collect();
            let unauth: Vec<oneshot::Sender<CloseReason>> =
                state.unauth_closers.drain().map(|(_, tx)| tx).collect();
            (auth, unauth)
        };
        for tx in unauth_closers {
            let _ = tx.send(reason);
        }
        for entry in auth_entries {
            entry.close_and_fail_pending(reason);
        }
    }

    /// Permanently marks the hub as shutting down (refusing new slots and authentications)
    /// and closes every authenticated and not-yet-authenticated connection.
    pub fn close_all_for_shutdown(&self) {
        self.lock_state().shutting_down = true;
        self.close_all(CloseReason::Shutdown);
    }

    /// Sends a `payRequest` to the connected wallet for `pubkey` and returns a handle that
    /// resolves when the wallet answers, disconnects, or is cancelled.
    pub fn ask_pay_terms(
        &self,
        pubkey: &str,
        address: String,
    ) -> Result<PendingAnswer<K, ValidatedPayResponse>, ForwardError> {
        self.enqueue_question(
            pubkey,
            |id| ServerMessage::PayRequest { id, address },
            PendingQuestion::Pay,
        )
    }

    /// Sends an `invoiceRequest` to the connected wallet for `pubkey` and returns a handle
    /// that resolves when the wallet answers, disconnects, or is cancelled.
    pub fn ask_invoice(
        &self,
        pubkey: &str,
        address: String,
        amount_msat: u64,
        comment: Option<String>,
        payer_data: Option<serde_json::Value>,
    ) -> Result<PendingAnswer<K, ValidatedInvoiceResponse>, ForwardError> {
        self.enqueue_question(
            pubkey,
            |id| ServerMessage::InvoiceRequest {
                id,
                address,
                amount_msat,
                comment,
                payer_data,
            },
            PendingQuestion::Invoice,
        )
    }

    fn enqueue_question<T>(
        &self,
        pubkey: &str,
        build_msg: impl FnOnce(u64) -> ServerMessage,
        wrap_tx: impl FnOnce(oneshot::Sender<Result<T, ForwardError>>) -> PendingQuestion,
    ) -> Result<PendingAnswer<K, T>, ForwardError> {
        let mut dropped_entry: Option<(AuthenticatedEntry, CloseReason)> = None;
        let result = {
            let mut state = self.lock_state();
            let Some(entry) = state.authenticated.get_mut(pubkey) else {
                self.inner
                    .counters
                    .wallet_offline
                    .fetch_add(1, Ordering::Relaxed);
                return Err(ForwardError::WalletOffline);
            };
            if entry.pending.len() >= MAX_PENDING_QUESTIONS_PER_WALLET {
                return Err(ForwardError::TooManyPendingQuestions);
            }
            let id = entry.next_question_id;
            let msg = build_msg(id);
            match entry.tx.try_send(msg) {
                Ok(()) => {
                    entry.next_question_id += 1;
                    let conn_id = entry.conn_id;
                    let (tx, rx) = oneshot::channel();
                    entry.pending.insert(id, wrap_tx(tx));
                    Ok(PendingAnswer {
                        hub: self.clone(),
                        pubkey: pubkey.to_string(),
                        conn_id,
                        question_id: id,
                        rx: Some(rx),
                    })
                }
                Err(TrySendError::Full(_)) => {
                    if let Some(old) = state.authenticated.remove(pubkey) {
                        dropped_entry = Some((old, CloseReason::QueueFull));
                    }
                    Err(ForwardError::Disconnected)
                }
                Err(TrySendError::Closed(_)) => {
                    if let Some(old) = state.authenticated.remove(pubkey) {
                        dropped_entry = Some((old, CloseReason::Replaced));
                    }
                    Err(ForwardError::Disconnected)
                }
            }
        };

        if let Some((entry, reason)) = dropped_entry {
            entry.close_and_fail_pending(reason);
        }
        result
    }

    /// Delivers a validated wallet message arrived on `(pubkey, conn_id)` to its matching
    /// pending question, if any.
    ///
    /// Matches only against the questions of the connection it arrived on, and only when the
    /// message kind matches the pending question kind.
    pub fn deliver_answer(
        &self,
        pubkey: &str,
        conn_id: ConnectionId,
        msg: WalletMessage,
    ) -> DeliverOutcome {
        let mut state = self.lock_state();
        let Some(entry) = state.authenticated.get_mut(pubkey) else {
            return DeliverOutcome::DroppedStaleConnection;
        };
        if entry.conn_id != conn_id {
            return DeliverOutcome::DroppedStaleConnection;
        }

        let id = msg.id();
        let matches_kind = match (entry.pending.get(&id), &msg) {
            (None, _) => return DeliverOutcome::UnknownId { id },
            (Some(PendingQuestion::Pay(_)), WalletMessage::PayResponse(_))
            | (Some(PendingQuestion::Invoice(_)), WalletMessage::InvoiceResponse(_))
            | (Some(_), WalletMessage::Error(_)) => true,
            (Some(PendingQuestion::Pay(_)), WalletMessage::InvoiceResponse(_))
            | (Some(PendingQuestion::Invoice(_)), WalletMessage::PayResponse(_)) => false,
        };
        if !matches_kind {
            return DeliverOutcome::WrongKind { id };
        }

        let Some(question) = entry.pending.remove(&id) else {
            return DeliverOutcome::UnknownId { id };
        };
        drop(state);

        match (question, msg) {
            (PendingQuestion::Pay(tx), WalletMessage::PayResponse(resp)) => {
                if tx.send(Ok(resp)).is_ok() {
                    self.inner.counters.answered.fetch_add(1, Ordering::Relaxed);
                }
            }
            (PendingQuestion::Invoice(tx), WalletMessage::InvoiceResponse(resp)) => {
                if tx.send(Ok(resp)).is_ok() {
                    self.inner.counters.answered.fetch_add(1, Ordering::Relaxed);
                }
            }
            (question, WalletMessage::Error(err)) => {
                let sent = match question {
                    PendingQuestion::Pay(tx) => tx
                        .send(Err(ForwardError::WalletRefused(err.reason().to_string())))
                        .is_ok(),
                    PendingQuestion::Invoice(tx) => tx
                        .send(Err(ForwardError::WalletRefused(err.reason().to_string())))
                        .is_ok(),
                };
                if sent {
                    self.inner
                        .counters
                        .refused_by_wallet
                        .fetch_add(1, Ordering::Relaxed);
                }
            }
            _ => {}
        }

        DeliverOutcome::Delivered
    }

    fn remove_pending_question(
        &self,
        pubkey: &str,
        conn_id: ConnectionId,
        question_id: u64,
    ) -> bool {
        let mut state = self.lock_state();
        if let Some(entry) = state.authenticated.get_mut(pubkey)
            && entry.conn_id == conn_id
        {
            return entry.pending.remove(&question_id).is_some();
        }
        false
    }

    /// Sends a `balance` message to the connected wallet for `pubkey`, if one is connected.
    ///
    /// A full outbound queue closes the connection, just as for forwarded questions.
    pub fn send_balance(&self, pubkey: &str, balance_msat: u64) -> bool {
        let mut dropped_entry: Option<(AuthenticatedEntry, CloseReason)> = None;
        let sent = {
            let mut state = self.lock_state();
            let Some(entry) = state.authenticated.get_mut(pubkey) else {
                return false;
            };
            match entry.tx.try_send(ServerMessage::Balance { balance_msat }) {
                Ok(()) => true,
                Err(TrySendError::Full(_)) => {
                    if let Some(old) = state.authenticated.remove(pubkey) {
                        dropped_entry = Some((old, CloseReason::QueueFull));
                    }
                    false
                }
                Err(TrySendError::Closed(_)) => {
                    if let Some(old) = state.authenticated.remove(pubkey) {
                        dropped_entry = Some((old, CloseReason::Replaced));
                    }
                    false
                }
            }
        };

        if let Some((entry, reason)) = dropped_entry {
            entry.close_and_fail_pending(reason);
        }
        sent
    }

    /// Returns a snapshot of the forwarding counters since start-up.
    pub fn counters(&self) -> HubCountersSnapshot {
        HubCountersSnapshot {
            answered: self.inner.counters.answered.load(Ordering::Relaxed),
            refused_by_wallet: self
                .inner
                .counters
                .refused_by_wallet
                .load(Ordering::Relaxed),
            timed_out: self.inner.counters.timed_out.load(Ordering::Relaxed),
            wallet_offline: self.inner.counters.wallet_offline.load(Ordering::Relaxed),
        }
    }

    pub fn connected_count(&self) -> usize {
        self.lock_state().authenticated.len()
    }

    pub fn unauthenticated_count(&self) -> usize {
        self.lock_state().unauth_total
    }

    pub fn is_connected(&self, pubkey: &str) -> bool {
        self.lock_state().authenticated.contains_key(pubkey)
    }
}

/// RAII guard for a not-yet-authenticated connection place in [`Hub`].
pub struct UnauthSlot<K: Eq + Hash + Clone> {
    hub: Hub<K>,
    unauth_id: u64,
    client_key: K,
    close_rx: oneshot::Receiver<CloseReason>,
    released: bool,
}

impl<K: Eq + Hash + Clone> UnauthSlot<K> {
    /// Receiver that resolves if the hub closes all connections before authentication finishes.
    pub fn close_rx_mut(&mut self) -> &mut oneshot::Receiver<CloseReason> {
        &mut self.close_rx
    }
}

impl<K: Eq + Hash + Clone> Drop for UnauthSlot<K> {
    fn drop(&mut self) {
        if !self.released {
            self.hub
                .release_unauthenticated(self.unauth_id, &self.client_key);
        }
    }
}

/// RAII handle for an authenticated wallet connection registered in [`Hub`].
///
/// Dropping it removes this connection from the hub (without disturbing a newer replacement).
pub struct AuthConnection<K: Eq + Hash + Clone> {
    hub: Hub<K>,
    pubkey: String,
    conn_id: ConnectionId,
    rx: mpsc::Receiver<ServerMessage>,
    close_rx: oneshot::Receiver<CloseReason>,
}

impl<K: Eq + Hash + Clone> AuthConnection<K> {
    pub const fn conn_id(&self) -> ConnectionId {
        self.conn_id
    }

    pub fn pubkey(&self) -> &str {
        &self.pubkey
    }

    pub fn channels_mut(
        &mut self,
    ) -> (
        &mut mpsc::Receiver<ServerMessage>,
        &mut oneshot::Receiver<CloseReason>,
    ) {
        (&mut self.rx, &mut self.close_rx)
    }

    pub fn deliver_answer(&self, msg: WalletMessage) -> DeliverOutcome {
        self.hub.deliver_answer(&self.pubkey, self.conn_id, msg)
    }
}

impl<K: Eq + Hash + Clone> Drop for AuthConnection<K> {
    fn drop(&mut self) {
        self.hub.remove_connection(&self.pubkey, self.conn_id);
    }
}

/// In-flight LNURL-pay question waiting on a connected wallet.
///
/// Dropping it removes the question from the wallet's pending table so timed-out or
/// disconnected payers never leak slots out of the 16-question cap.
pub struct PendingAnswer<K: Eq + Hash + Clone, T> {
    hub: Hub<K>,
    pubkey: String,
    conn_id: ConnectionId,
    question_id: u64,
    rx: Option<oneshot::Receiver<Result<T, ForwardError>>>,
}

impl<K: Eq + Hash + Clone, T> PendingAnswer<K, T> {
    pub const fn question_id(&self) -> u64 {
        self.question_id
    }

    /// Waits for the wallet's validated answer or a disconnect/refusal error.
    pub async fn recv(&mut self) -> Result<T, ForwardError> {
        let Some(rx) = self.rx.as_mut() else {
            return Err(ForwardError::Disconnected);
        };
        match rx.await {
            Ok(res) => res,
            Err(_) => Err(ForwardError::Disconnected),
        }
    }

    /// Cancels the pending question after the forwarding timeout elapsed and increments
    /// the timeout counter if the question was still waiting.
    pub fn cancel_on_timeout(&mut self) {
        self.rx = None;
        if self
            .hub
            .remove_pending_question(&self.pubkey, self.conn_id, self.question_id)
        {
            self.hub
                .inner
                .counters
                .timed_out
                .fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl<K: Eq + Hash + Clone, T> Drop for PendingAnswer<K, T> {
    fn drop(&mut self) {
        let _ = self
            .hub
            .remove_pending_question(&self.pubkey, self.conn_id, self.question_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::parse_wallet_message;

    fn pay_resp(id: u64) -> WalletMessage {
        let raw = format!(
            r#"{{"type":"payResponse","id":{id},"minSendableMsat":1000,"maxSendableMsat":10000,"metadata":"[[\"text/plain\",\"hi\"]]"}}"#
        );
        match parse_wallet_message(&raw) {
            Ok(msg) => msg,
            Err(err) => panic!("parse payResponse: {err}"),
        }
    }

    fn inv_resp(id: u64) -> WalletMessage {
        let raw =
            format!(r#"{{"type":"invoiceResponse","id":{id},"paymentRequest":"lnbc100n1p0abc"}}"#);
        match parse_wallet_message(&raw) {
            Ok(msg) => msg,
            Err(err) => panic!("parse invoiceResponse: {err}"),
        }
    }

    fn err_resp(id: u64, reason: &str) -> WalletMessage {
        let raw = format!(r#"{{"type":"error","id":{id},"reason":"{reason}"}}"#);
        match parse_wallet_message(&raw) {
            Ok(msg) => msg,
            Err(err) => panic!("parse error: {err}"),
        }
    }

    #[test]
    fn answers_matched_only_on_own_connection_and_kind_and_17th_refused() {
        let hub: Hub<u32> = Hub::new(10);
        let slot_a = match hub.acquire_unauthenticated(1) {
            Ok(s) => s,
            Err(err) => panic!("acquire slot_a: {err:?}"),
        };
        let slot_b = match hub.acquire_unauthenticated(2) {
            Ok(s) => s,
            Err(err) => panic!("acquire slot_b: {err:?}"),
        };
        let mut conn_a = match hub.authenticate(slot_a, "pk_a".to_string()) {
            Ok(c) => c,
            Err(err) => panic!("auth a: {err:?}"),
        };
        let conn_b = match hub.authenticate(slot_b, "pk_b".to_string()) {
            Ok(c) => c,
            Err(err) => panic!("auth b: {err:?}"),
        };

        // Ask 16 questions on wallet A; the 17th must be refused immediately.
        let mut pending = Vec::new();
        for i in 0..MAX_PENDING_QUESTIONS_PER_WALLET {
            let p = match hub.ask_pay_terms("pk_a", format!("alice{i}@example.com")) {
                Ok(p) => p,
                Err(err) => panic!("ask #{i}: {err}"),
            };
            pending.push(p);
        }
        assert!(matches!(
            hub.ask_pay_terms("pk_a", "overflow@example.com".to_string()),
            Err(ForwardError::TooManyPendingQuestions)
        ));

        let q1_id = pending[0].question_id();

        // Wallet B cannot answer wallet A's question even with the exact same question id.
        assert_eq!(
            conn_b.deliver_answer(pay_resp(q1_id)),
            DeliverOutcome::UnknownId { id: q1_id }
        );

        // Wallet A answering a payRequest with an invoiceResponse (wrong kind) is dropped
        // and leaves the pending question intact so the real answer still succeeds.
        assert_eq!(
            conn_a.deliver_answer(inv_resp(q1_id)),
            DeliverOutcome::WrongKind { id: q1_id }
        );
        assert_eq!(
            conn_a.deliver_answer(pay_resp(q1_id)),
            DeliverOutcome::Delivered
        );
        let q1_ans = pending[0].rx.as_mut().and_then(|rx| rx.try_recv().ok());
        assert!(matches!(q1_ans, Some(Ok(r)) if r.id() == q1_id));

        // Dropping/resolving one question frees a slot for a new invoice question.
        let mut inv_q =
            match hub.ask_invoice("pk_a", "alice@example.com".to_string(), 5_000, None, None) {
                Ok(p) => p,
                Err(err) => panic!("ask_invoice: {err}"),
            };
        let inv_id = inv_q.question_id();
        // Answering invoiceRequest with payResponse is wrong kind; error matches either kind.
        assert_eq!(
            conn_a.deliver_answer(pay_resp(inv_id)),
            DeliverOutcome::WrongKind { id: inv_id }
        );
        assert_eq!(
            conn_a.deliver_answer(err_resp(inv_id, "low balance")),
            DeliverOutcome::Delivered
        );
        let inv_ans = inv_q.rx.as_mut().and_then(|rx| rx.try_recv().ok());
        assert_eq!(
            inv_ans,
            Some(Err(ForwardError::WalletRefused("low balance".to_string())))
        );

        // Counters recorded answered=1, refused_by_wallet=1; check timeout & offline too.
        pending[1].cancel_on_timeout();
        assert!(matches!(
            hub.ask_pay_terms("pk_offline", "bob@example.com".to_string()),
            Err(ForwardError::WalletOffline)
        ));
        assert_eq!(
            hub.counters(),
            HubCountersSnapshot {
                answered: 1,
                refused_by_wallet: 1,
                timed_out: 1,
                wallet_offline: 1,
            }
        );

        // Drain outbound messages so conn_a stays alive through the test.
        assert!(conn_a.rx.try_recv().is_ok());
    }

    #[test]
    fn replacement_fails_old_questions_and_late_drop_keeps_replacement() {
        let hub: Hub<u32> = Hub::new(1); // capacity 1: replacement for same pubkey must still work!

        let s1 = match hub.acquire_unauthenticated(1) {
            Ok(s) => s,
            Err(err) => panic!("acquire s1: {err:?}"),
        };
        let mut old_conn = match hub.authenticate(s1, "pk_a".to_string()) {
            Ok(c) => c,
            Err(err) => panic!("auth old: {err:?}"),
        };
        let mut old_q = match hub.ask_pay_terms("pk_a", "alice@example.com".to_string()) {
            Ok(q) => q,
            Err(err) => panic!("ask old: {err}"),
        };

        // Different pubkey is refused while at max_connections=1.
        let s_other = match hub.acquire_unauthenticated(2) {
            Ok(s) => s,
            Err(err) => panic!("acquire s_other: {err:?}"),
        };
        assert_eq!(
            hub.authenticate(s_other, "pk_other".to_string()).err(),
            Some(AuthenticateError::MaxConnectionsReached)
        );
        assert_eq!(hub.unauthenticated_count(), 0);

        // Same pubkey replaces old_conn even when at capacity.
        let s2 = match hub.acquire_unauthenticated(1) {
            Ok(s) => s,
            Err(err) => panic!("acquire s2: {err:?}"),
        };
        let new_conn = match hub.authenticate(s2, "pk_a".to_string()) {
            Ok(c) => c,
            Err(err) => panic!("auth new: {err:?}"),
        };

        // Old connection was told to close and its waiting question failed at once.
        assert_eq!(old_conn.close_rx.try_recv(), Ok(CloseReason::Replaced));
        let old_res = old_q.rx.as_mut().and_then(|rx| rx.try_recv().ok());
        assert_eq!(old_res, Some(Err(ForwardError::Disconnected)));

        // An answer arriving late on old_conn is dropped as stale.
        assert_eq!(
            old_conn.deliver_answer(pay_resp(old_q.question_id())),
            DeliverOutcome::DroppedStaleConnection
        );

        // Dropping old_conn later must NOT remove new_conn.
        drop(old_conn);
        assert!(hub.is_connected("pk_a"));
        assert_eq!(hub.connected_count(), 1);

        // New connection still receives and answers questions.
        let mut new_q = match hub.ask_pay_terms("pk_a", "alice@example.com".to_string()) {
            Ok(q) => q,
            Err(err) => panic!("ask new: {err}"),
        };
        assert_eq!(
            new_conn.deliver_answer(pay_resp(new_q.question_id())),
            DeliverOutcome::Delivered
        );
        assert!(matches!(
            new_q.rx.as_mut().and_then(|rx| rx.try_recv().ok()),
            Some(Ok(_))
        ));

        // Dropping new_conn removes pk_a.
        drop(new_conn);
        assert!(!hub.is_connected("pk_a"));
        assert_eq!(hub.connected_count(), 0);
    }

    #[test]
    fn unauthenticated_per_client_and_total_limits_enforced_and_released() {
        let hub: Hub<u32> = Hub::new(10);

        // Up to 4 unauthenticated slots per client key; 5th is refused.
        let mut client0 = Vec::new();
        for _ in 0..MAX_UNAUTHENTICATED_PER_CLIENT {
            let slot = match hub.acquire_unauthenticated(0) {
                Ok(s) => s,
                Err(err) => panic!("acquire client0: {err:?}"),
            };
            client0.push(slot);
        }
        assert_eq!(
            hub.acquire_unauthenticated(0).err(),
            Some(AcquireUnauthError::PerClientLimit)
        );

        // Fill remaining places up to MAX_UNAUTHENTICATED_CONNECTIONS (256 total) across other keys.
        let mut others = Vec::new();
        let mut key = 1u32;
        while hub.unauthenticated_count() < MAX_UNAUTHENTICATED_CONNECTIONS {
            for _ in 0..MAX_UNAUTHENTICATED_PER_CLIENT {
                if hub.unauthenticated_count() == MAX_UNAUTHENTICATED_CONNECTIONS {
                    break;
                }
                let slot = match hub.acquire_unauthenticated(key) {
                    Ok(s) => s,
                    Err(err) => panic!("acquire key {key}: {err:?}"),
                };
                others.push(slot);
            }
            key += 1;
        }
        assert_eq!(hub.unauthenticated_count(), MAX_UNAUTHENTICATED_CONNECTIONS);

        // Fresh client key hits TotalLimit.
        assert_eq!(
            hub.acquire_unauthenticated(999_999).err(),
            Some(AcquireUnauthError::TotalLimit)
        );

        // Dropping one slot frees both the total count and that client's count.
        client0.pop();
        assert_eq!(
            hub.unauthenticated_count(),
            MAX_UNAUTHENTICATED_CONNECTIONS - 1
        );
        assert!(hub.acquire_unauthenticated(0).is_ok());

        drop(client0);
        drop(others);
        assert_eq!(hub.unauthenticated_count(), 0);
    }
}
