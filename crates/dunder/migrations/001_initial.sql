-- Initial Dunder schema (version 1).
-- Units:
--   *_msat: integer millisatoshi (Lightning payment amounts and fees)
--   *_sat:  integer satoshi (on-chain amounts, channel sizes, pushed amounts)
--   *_at:   integer Unix timestamp in seconds (UTC)

CREATE TABLE channel_request (
    id INTEGER PRIMARY KEY,
    kind TEXT NOT NULL
        CHECK (kind IN ('receive', 'purchase')),
    pubkey TEXT NOT NULL
        CHECK (length(pubkey) = 66 AND pubkey = lower(pubkey) AND pubkey NOT GLOB '*[^0-9a-f]*'),
    payment_hash TEXT NOT NULL UNIQUE
        CHECK (length(payment_hash) = 64 AND payment_hash = lower(payment_hash) AND payment_hash NOT GLOB '*[^0-9a-f]*'),
    preimage TEXT NOT NULL UNIQUE
        CHECK (length(preimage) = 64 AND preimage = lower(preimage) AND preimage NOT GLOB '*[^0-9a-f]*'),
    invoice TEXT NULL
        CHECK (invoice IS NULL OR length(trim(invoice)) > 0),
    lnd_add_index INTEGER NULL
        CHECK (lnd_add_index IS NULL OR lnd_add_index > 0),
    invoice_amount_msat INTEGER NOT NULL
        CHECK (invoice_amount_msat > 0),
    fee_msat INTEGER NOT NULL
        CHECK (fee_msat >= 0),
    capacity_sat INTEGER NOT NULL
        CHECK (capacity_sat > 0),
    push_sat INTEGER NOT NULL
        CHECK (push_sat >= 0),
    state TEXT NOT NULL
        CHECK (state IN ('registered', 'settling', 'settled', 'opened', 'cancelled', 'review', 'refunded')),
    -- What lnd reported as paid when the invoice settled (its amt_paid_msat). It does not
    -- shrink if a part later fails: a shortfall is read from request_htlc.resolution.
    amount_paid_msat INTEGER NULL
        CHECK (amount_paid_msat IS NULL OR amount_paid_msat >= 0),
    channel_point TEXT NULL,
    note TEXT NULL,
    created_at INTEGER NOT NULL,
    -- Earliest Unix timestamp when the hold invoice can expire (computed before calling lnd;
    -- lnd measures expiry from its own creation time, so the invoice carries the exact expiry).
    expires_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    settled_at INTEGER NULL,
    opened_at INTEGER NULL,

    UNIQUE (id, pubkey, capacity_sat, push_sat),
    CHECK (push_sat < capacity_sat),
    CHECK (kind != 'purchase' OR (push_sat = 0 AND fee_msat = invoice_amount_msat)),
    CHECK (kind != 'receive' OR push_sat > 0),
    CHECK (kind != 'receive' OR (push_sat <= invoice_amount_msat / 1000 AND fee_msat = invoice_amount_msat - push_sat * 1000)),
    CHECK (state != 'opened' OR (channel_point IS NOT NULL AND length(trim(channel_point)) > 0)),
    CHECK (state = 'opened' OR channel_point IS NULL),
    CHECK (state NOT IN ('settled', 'opened', 'review', 'refunded') OR (amount_paid_msat IS NOT NULL AND amount_paid_msat >= invoice_amount_msat)),
    CHECK (state IN ('settled', 'opened', 'review', 'refunded') OR amount_paid_msat IS NULL),
    CHECK ((invoice IS NULL) = (lnd_add_index IS NULL))
) STRICT;

CREATE INDEX idx_channel_request_pubkey_state ON channel_request(pubkey, state);

-- A wallet has at most one paid request that is not finished. The held-payment checks
-- refuse a second one; this refuses it again if they are ever wrong or bypassed.
CREATE UNIQUE INDEX idx_channel_request_one_paid_per_wallet ON channel_request(pubkey)
    WHERE state IN ('settling', 'settled', 'review');
CREATE INDEX idx_channel_request_pubkey_created_at ON channel_request(pubkey, created_at DESC, id DESC);
CREATE INDEX idx_channel_request_pubkey_id ON channel_request(pubkey, id DESC);
CREATE INDEX idx_channel_request_state ON channel_request(state);
CREATE INDEX idx_channel_request_created_at_kind ON channel_request(created_at, kind);
CREATE INDEX idx_channel_request_opened_at_kind
    ON channel_request(opened_at, kind)
    WHERE opened_at IS NOT NULL;
CREATE UNIQUE INDEX idx_channel_request_channel_point
    ON channel_request(channel_point)
    WHERE channel_point IS NOT NULL;

CREATE TABLE request_htlc (
    request_id INTEGER NOT NULL
        REFERENCES channel_request(id),
    -- Stored as unsigned 64-bit decimal text because lnd alias channel IDs exceed
    -- SQLite's signed 64-bit INTEGER range.
    -- One spelling per number (no leading zero), so that the primary key cannot hold the
    -- same HTLC twice.
    chan_id TEXT NOT NULL
        CHECK (length(chan_id) BETWEEN 1 AND 20 AND chan_id NOT GLOB '*[^0-9]*'
               AND (chan_id = '0' OR chan_id NOT GLOB '0*')),
    htlc_index TEXT NOT NULL
        CHECK (length(htlc_index) BETWEEN 1 AND 20 AND htlc_index NOT GLOB '*[^0-9]*'
               AND (htlc_index = '0' OR htlc_index NOT GLOB '0*')),
    amount_msat INTEGER NOT NULL
        CHECK (amount_msat >= 0),
    expiry_height INTEGER NOT NULL
        CHECK (expiry_height >= 0),
    resolution TEXT NOT NULL
        CHECK (resolution IN ('pending', 'settled', 'failed')),
    -- How lnd says the part became final: 1 in the channel, 0 on-chain. Set with the resolution.
    offchain INTEGER NULL
        CHECK (offchain IS NULL OR offchain IN (0, 1)),

    PRIMARY KEY (chan_id, htlc_index),
    CHECK ((resolution = 'pending') = (offchain IS NULL))
) STRICT;

CREATE INDEX idx_request_htlc_request_id_resolution ON request_htlc(request_id, resolution);

CREATE TABLE channel_open_attempt (
    id TEXT PRIMARY KEY
        CHECK (length(id) = 32 AND id = lower(id) AND id NOT GLOB '*[^0-9a-f]*'),
    request_id INTEGER NOT NULL,
    pubkey TEXT NOT NULL
        CHECK (length(pubkey) = 66 AND pubkey = lower(pubkey) AND pubkey NOT GLOB '*[^0-9a-f]*'),
    state TEXT NOT NULL
        CHECK (state IN ('reserved', 'sent', 'unknown', 'opened', 'cancelled')),
    capacity_sat INTEGER NOT NULL
        CHECK (capacity_sat > 0),
    push_sat INTEGER NOT NULL
        CHECK (push_sat >= 0 AND push_sat < capacity_sat),
    zero_conf INTEGER NOT NULL
        CHECK (zero_conf IN (0, 1)),
    taproot INTEGER NOT NULL
        CHECK (taproot IN (0, 1)),
    baseline_open_channel_points TEXT NOT NULL,
    baseline_closed_channel_points TEXT NOT NULL,
    channel_point TEXT NULL,
    failure_kind TEXT NULL
        CHECK (failure_kind IS NULL OR failure_kind IN ('rejected', 'ambiguous')),
    error TEXT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,

    CHECK (state != 'opened' OR (channel_point IS NOT NULL AND length(trim(channel_point)) > 0)),
    CHECK (state = 'opened' OR channel_point IS NULL),
    -- An attempt whose result is unknown says why. With the rule that a set failure_kind
    -- never changes, a cancelled attempt without one was never sent to lnd.
    CHECK (state != 'unknown' OR failure_kind IS NOT NULL),
    FOREIGN KEY (request_id, pubkey, capacity_sat, push_sat)
        REFERENCES channel_request (id, pubkey, capacity_sat, push_sat)
) STRICT;

-- At most one active open attempt per wallet pubkey.
CREATE UNIQUE INDEX idx_channel_open_attempt_active_pubkey
    ON channel_open_attempt(pubkey)
    WHERE state IN ('reserved', 'sent', 'unknown');

-- At most one active or opened attempt per request (a request is paid out at most once).
CREATE UNIQUE INDEX idx_channel_open_attempt_active_or_opened_request
    ON channel_open_attempt(request_id)
    WHERE state IN ('reserved', 'sent', 'unknown', 'opened');

-- A funding channel point can be stored on at most one open attempt.
CREATE UNIQUE INDEX idx_channel_open_attempt_channel_point
    ON channel_open_attempt(channel_point)
    WHERE channel_point IS NOT NULL;

-- Supports per-wallet backoff queries over recently failed (cancelled) attempts.
CREATE INDEX idx_channel_open_attempt_pubkey_state_updated
    ON channel_open_attempt(pubkey, state, updated_at DESC);

-- Supports admin lookups of all attempts for a request (including cancelled) and paged attempt lists.
CREATE INDEX idx_channel_open_attempt_request_id
    ON channel_open_attempt(request_id, created_at DESC, id DESC);
CREATE INDEX idx_channel_open_attempt_created_at
    ON channel_open_attempt(created_at DESC, id DESC);
CREATE INDEX idx_channel_open_attempt_state_created_at
    ON channel_open_attempt(state, created_at DESC, id DESC);

CREATE TRIGGER trg_channel_open_attempt_before_insert
BEFORE INSERT ON channel_open_attempt
BEGIN
    SELECT RAISE(ABORT, 'channel_open_attempt refused while channel opening is paused')
    WHERE NOT EXISTS (
        SELECT 1 FROM runtime_setting
        WHERE id = 1 AND channel_opening_paused = 0
    );

    SELECT RAISE(ABORT, 'channel_open_attempt must start in reserved state')
    WHERE NEW.state != 'reserved';

    SELECT RAISE(ABORT, 'channel_open_attempt requires request in settled state')
    WHERE NOT EXISTS (
        SELECT 1 FROM channel_request
        WHERE id = NEW.request_id AND state = 'settled'
    );

    SELECT RAISE(ABORT, 'channel_open_attempt requires at least one recorded payment part')
    WHERE NOT EXISTS (
        SELECT 1 FROM request_htlc
        WHERE request_id = NEW.request_id
    );

    SELECT RAISE(ABORT, 'channel_open_attempt requires no pending payment parts')
    WHERE EXISTS (
        SELECT 1 FROM request_htlc
        WHERE request_id = NEW.request_id AND resolution = 'pending'
    );

    SELECT RAISE(ABORT, 'channel_open_attempt requires settled payment parts covering invoice_amount_msat')
    WHERE COALESCE(
        (SELECT SUM(amount_msat) FROM request_htlc
         WHERE request_id = NEW.request_id AND resolution = 'settled'),
        0
    ) < (SELECT invoice_amount_msat FROM channel_request WHERE id = NEW.request_id);
END;

CREATE TRIGGER trg_channel_request_state_transition
BEFORE UPDATE OF state ON channel_request
BEGIN
    SELECT RAISE(ABORT, 'disallowed channel_request state transition')
    WHERE NOT (
        (OLD.state = 'registered' AND NEW.state IN ('settling', 'cancelled'))
        OR (OLD.state = 'settling' AND NEW.state IN ('settled', 'cancelled'))
        OR (OLD.state = 'settled' AND NEW.state IN ('opened', 'review'))
        OR (OLD.state = 'settled' AND NEW.state = 'refunded' AND OLD.kind = 'purchase' AND NEW.kind = 'purchase')
        OR (OLD.state = 'review' AND NEW.state IN ('settled', 'refunded'))
    );

    SELECT RAISE(ABORT, 'channel_request state may only change to opened while an open attempt is active or opened')
    WHERE NEW.state != 'opened'
      AND EXISTS (
          SELECT 1 FROM channel_open_attempt
          WHERE request_id = OLD.id
            AND state IN ('reserved', 'sent', 'unknown', 'opened')
      );

    SELECT RAISE(ABORT, 'channel_request cannot become opened without a matching opened attempt')
    WHERE NEW.state = 'opened'
      AND NOT EXISTS (
          SELECT 1 FROM channel_open_attempt
          WHERE request_id = OLD.id
            AND state = 'opened'
            AND channel_point = NEW.channel_point
      );

    SELECT RAISE(ABORT, 'channel_request cannot be refunded while a payment part is pending')
    WHERE NEW.state = 'refunded'
      AND EXISTS (
          SELECT 1 FROM request_htlc
          WHERE request_id = OLD.id
            AND resolution = 'pending'
      );

    SELECT RAISE(ABORT, 'channel_request cannot become refunded without a matching refund_request action')
    WHERE NEW.state = 'refunded'
      AND NOT EXISTS (
          SELECT 1 FROM admin_action
          WHERE request_id = OLD.id
            AND action = 'refund_request'
            AND amount_msat <= COALESCE(
                (SELECT SUM(amount_msat) FROM request_htlc
                 WHERE request_id = OLD.id AND resolution = 'settled'),
                0
            )
      );

    SELECT RAISE(ABORT, 'channel_request cannot return to settled while a payment part is pending')
    WHERE OLD.state = 'review'
      AND NEW.state = 'settled'
      AND EXISTS (
          SELECT 1 FROM request_htlc
          WHERE request_id = OLD.id
            AND resolution = 'pending'
      );

    SELECT RAISE(ABORT, 'channel_request cannot return to settled unless settled payment parts cover invoice_amount_msat')
    WHERE OLD.state = 'review'
      AND NEW.state = 'settled'
      AND COALESCE(
          (SELECT SUM(amount_msat) FROM request_htlc
           WHERE request_id = OLD.id AND resolution = 'settled'),
          0
      ) < OLD.invoice_amount_msat;
END;

-- The terms of a request are fixed at registration.
CREATE TRIGGER trg_channel_request_terms_are_fixed
BEFORE UPDATE ON channel_request
BEGIN
    -- Compared on every update rather than with UPDATE OF: SQLite's rowid aliases
    -- (rowid, oid, _rowid_) would otherwise change `id` without firing the trigger.
    SELECT RAISE(ABORT, 'channel_request terms cannot change after registration')
    WHERE NEW.id IS NOT OLD.id
       OR NEW.kind IS NOT OLD.kind
       OR NEW.pubkey IS NOT OLD.pubkey
       OR NEW.payment_hash IS NOT OLD.payment_hash
       OR NEW.preimage IS NOT OLD.preimage
       OR NEW.invoice_amount_msat IS NOT OLD.invoice_amount_msat
       OR NEW.fee_msat IS NOT OLD.fee_msat
       OR NEW.capacity_sat IS NOT OLD.capacity_sat
       OR NEW.push_sat IS NOT OLD.push_sat;
END;

-- The created invoice, its lnd add index, what was paid, and which channel was opened
-- cannot be rewritten once recorded.
CREATE TRIGGER trg_channel_request_outcome_is_fixed
BEFORE UPDATE OF invoice, lnd_add_index, amount_paid_msat, channel_point ON channel_request
BEGIN
    SELECT RAISE(ABORT, 'channel_request invoice, lnd_add_index, amount_paid_msat and channel_point cannot change once set')
    WHERE (OLD.invoice IS NOT NULL AND NEW.invoice IS NOT OLD.invoice)
       OR (OLD.lnd_add_index IS NOT NULL AND NEW.lnd_add_index IS NOT OLD.lnd_add_index)
       OR (OLD.amount_paid_msat IS NOT NULL AND NEW.amount_paid_msat IS NOT OLD.amount_paid_msat)
       OR (OLD.channel_point IS NOT NULL AND NEW.channel_point IS NOT OLD.channel_point);
END;

-- A payment part is only recorded for a settled request and always starts as pending.
CREATE TRIGGER trg_request_htlc_before_insert
BEFORE INSERT ON request_htlc
BEGIN
    SELECT RAISE(ABORT, 'request_htlc must start in pending resolution')
    WHERE NEW.resolution != 'pending';

    SELECT RAISE(ABORT, 'request_htlc requires request in settled state')
    WHERE NOT EXISTS (
        SELECT 1 FROM channel_request
        WHERE id = NEW.request_id AND state = 'settled'
    );
END;

-- A payment part keeps its request, channel, HTLC index, amount and expiry, and its
-- resolution only moves from pending to settled or failed.
CREATE TRIGGER trg_request_htlc_before_update
BEFORE UPDATE ON request_htlc
BEGIN
    SELECT RAISE(ABORT, 'request_htlc identity and terms cannot change')
    WHERE NEW.request_id IS NOT OLD.request_id
       OR NEW.chan_id IS NOT OLD.chan_id
       OR NEW.htlc_index IS NOT OLD.htlc_index
       OR NEW.amount_msat IS NOT OLD.amount_msat
       OR NEW.expiry_height IS NOT OLD.expiry_height;

    SELECT RAISE(ABORT, 'disallowed request_htlc resolution transition')
    WHERE NOT (
        OLD.resolution = 'pending'
        AND NEW.resolution IN ('settled', 'failed')
    );
END;

-- An open attempt keeps its request and terms, only moves forward, and never changes once
-- it is opened or cancelled, with one narrow exception: a sent cancelled attempt
-- (`failure_kind IS NOT NULL`) may move `cancelled -> opened` when a matching
-- `mark_attempt_opened` admin action exists for this attempt and channel point and nothing
-- else on the row changes. Without this, cancelling an opened attempt would free its
-- request for a second payout.
CREATE TRIGGER trg_channel_open_attempt_before_update
BEFORE UPDATE ON channel_open_attempt
BEGIN
    SELECT RAISE(ABORT, 'final channel_open_attempt cannot be modified')
    WHERE OLD.state = 'opened'
       OR (
           OLD.state = 'cancelled'
           AND NOT (
               NEW.state = 'opened'
               AND OLD.failure_kind IS NOT NULL
               AND NEW.channel_point IS NOT NULL
               AND length(trim(NEW.channel_point)) > 0
               AND NEW.error IS OLD.error
               AND EXISTS (
                   SELECT 1 FROM admin_action
                   WHERE action = 'mark_attempt_opened'
                     AND attempt_id = OLD.id
                     AND channel_point = NEW.channel_point
               )
           )
       );

    SELECT RAISE(ABORT, 'channel_open_attempt identity and terms cannot change')
    WHERE NEW.id IS NOT OLD.id
       OR NEW.request_id IS NOT OLD.request_id
       OR NEW.pubkey IS NOT OLD.pubkey
       OR NEW.capacity_sat IS NOT OLD.capacity_sat
       OR NEW.push_sat IS NOT OLD.push_sat
       OR NEW.zero_conf IS NOT OLD.zero_conf
       OR NEW.taproot IS NOT OLD.taproot
       OR NEW.baseline_open_channel_points IS NOT OLD.baseline_open_channel_points
       OR NEW.baseline_closed_channel_points IS NOT OLD.baseline_closed_channel_points
       OR NEW.created_at IS NOT OLD.created_at
       OR (OLD.failure_kind IS NOT NULL AND NEW.failure_kind IS NOT OLD.failure_kind);

    SELECT RAISE(ABORT, 'disallowed channel_open_attempt state transition')
    WHERE NEW.state IS NOT OLD.state
      AND NOT (
          (OLD.state = 'reserved' AND NEW.state IN ('sent', 'cancelled'))
          OR (OLD.state = 'sent' AND NEW.state IN ('opened', 'unknown'))
          OR (OLD.state = 'unknown' AND NEW.state IN ('opened', 'cancelled'))
          OR (OLD.state = 'cancelled' AND NEW.state = 'opened')
      );

    SELECT RAISE(ABORT, 'channel_open_attempt channel_point cannot change once set')
    WHERE OLD.channel_point IS NOT NULL AND NEW.channel_point IS NOT OLD.channel_point;
END;

-- Requests, payment parts and open attempts are the record of what Dunder owes and has paid.
CREATE TRIGGER trg_channel_request_no_delete
BEFORE DELETE ON channel_request
BEGIN
    SELECT RAISE(ABORT, 'channel_request rows cannot be deleted');
END;

CREATE TRIGGER trg_request_htlc_no_delete
BEFORE DELETE ON request_htlc
BEGIN
    SELECT RAISE(ABORT, 'request_htlc rows cannot be deleted');
END;

CREATE TRIGGER trg_channel_open_attempt_no_delete
BEFORE DELETE ON channel_open_attempt
BEGIN
    SELECT RAISE(ABORT, 'channel_open_attempt rows cannot be deleted');
END;

CREATE TABLE admin (
    pubkey TEXT PRIMARY KEY
        CHECK (length(pubkey) = 66 AND pubkey = lower(pubkey) AND pubkey NOT GLOB '*[^0-9a-f]*'),
    name TEXT NOT NULL
        CHECK (length(trim(name)) > 0),
    created_at INTEGER NOT NULL
) STRICT;

CREATE TABLE admin_session (
    token_hash TEXT PRIMARY KEY
        CHECK (length(token_hash) = 64 AND token_hash = lower(token_hash) AND token_hash NOT GLOB '*[^0-9a-f]*'),
    pubkey TEXT NOT NULL
        REFERENCES admin(pubkey) ON DELETE CASCADE,
    created_at INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL
) STRICT;

CREATE INDEX idx_admin_session_pubkey ON admin_session(pubkey);

-- Singleton row holding operator-toggled runtime settings that persist across restarts.
CREATE TABLE runtime_setting (
    id INTEGER PRIMARY KEY
        CHECK (id = 1),
    channel_opening_paused INTEGER NOT NULL
        CHECK (channel_opening_paused IN (0, 1)),
    updated_at INTEGER NOT NULL
) STRICT;

INSERT INTO runtime_setting (id, channel_opening_paused, updated_at)
VALUES (1, 0, 0);

CREATE TRIGGER trg_runtime_setting_no_delete
BEFORE DELETE ON runtime_setting
BEGIN
    SELECT RAISE(ABORT, 'runtime_setting row cannot be deleted');
END;

-- Append-only audit log of money-affecting admin actions.
-- Admin pubkey and name are copied at the time (no FK to admin) so the record stays
-- intact if the admin is later removed.
CREATE TABLE admin_action (
    id INTEGER PRIMARY KEY,
    admin_pubkey TEXT NOT NULL
        CHECK (length(admin_pubkey) = 66 AND admin_pubkey = lower(admin_pubkey) AND admin_pubkey NOT GLOB '*[^0-9a-f]*'),
    admin_name TEXT NOT NULL
        CHECK (length(trim(admin_name)) > 0),
    action TEXT NOT NULL
        CHECK (action IN (
            'pause_channel_opening',
            'resume_channel_opening',
            'refund_request',
            'return_to_settled',
            'acknowledge_channel',
            'mark_attempt_opened',
            'cancel_settling_request'
        )),
    request_id INTEGER NULL
        REFERENCES channel_request(id),
    attempt_id TEXT NULL
        REFERENCES channel_open_attempt(id),
    channel_point TEXT NULL
        CHECK (channel_point IS NULL OR length(trim(channel_point)) > 0),
    amount_msat INTEGER NULL
        CHECK (amount_msat IS NULL OR amount_msat >= 0),
    note TEXT NULL
        CHECK (note IS NULL OR length(trim(note)) > 0),
    created_at INTEGER NOT NULL,

    CHECK (
        (action IN ('pause_channel_opening', 'resume_channel_opening')
            AND request_id IS NULL AND attempt_id IS NULL AND channel_point IS NULL AND amount_msat IS NULL)
        OR (action = 'refund_request'
            AND request_id IS NOT NULL AND attempt_id IS NULL AND channel_point IS NULL AND note IS NOT NULL AND amount_msat IS NOT NULL)
        OR (action IN ('return_to_settled', 'cancel_settling_request')
            AND request_id IS NOT NULL AND attempt_id IS NULL AND channel_point IS NULL AND note IS NOT NULL AND amount_msat IS NULL)
        OR (action IN ('acknowledge_channel', 'mark_attempt_opened')
            AND request_id IS NOT NULL AND attempt_id IS NOT NULL AND channel_point IS NOT NULL AND note IS NOT NULL AND amount_msat IS NULL)
    )
) STRICT;

CREATE INDEX idx_admin_action_request_id ON admin_action(request_id, id DESC);
CREATE INDEX idx_admin_action_attempt_id ON admin_action(attempt_id, id DESC)
    WHERE attempt_id IS NOT NULL;
CREATE UNIQUE INDEX idx_admin_action_one_refund_per_request
    ON admin_action(request_id)
    WHERE action = 'refund_request';
CREATE UNIQUE INDEX idx_admin_action_one_ack_per_attempt_channel
    ON admin_action(attempt_id, channel_point)
    WHERE action = 'acknowledge_channel';

CREATE TRIGGER trg_admin_action_before_insert
BEFORE INSERT ON admin_action
BEGIN
    SELECT RAISE(ABORT, 'refund_request action requires request in a refundable state')
    WHERE NEW.action = 'refund_request'
      AND NOT EXISTS (
          SELECT 1 FROM channel_request
          WHERE id = NEW.request_id
            AND (state = 'review' OR (state = 'settled' AND kind = 'purchase'))
      );

    SELECT RAISE(ABORT, 'refund_request action refused while a payment part is pending')
    WHERE NEW.action = 'refund_request'
      AND EXISTS (
          SELECT 1 FROM request_htlc
          WHERE request_id = NEW.request_id
            AND resolution = 'pending'
      );

    SELECT RAISE(ABORT, 'refund_request action refused while an open attempt is active or opened')
    WHERE NEW.action = 'refund_request'
      AND EXISTS (
          SELECT 1 FROM channel_open_attempt
          WHERE request_id = NEW.request_id
            AND state IN ('reserved', 'sent', 'unknown', 'opened')
      );

    SELECT RAISE(ABORT, 'refund_request amount_msat exceeds settled payment parts')
    WHERE NEW.action = 'refund_request'
      AND NEW.amount_msat > COALESCE(
          (SELECT SUM(amount_msat) FROM request_htlc
           WHERE request_id = NEW.request_id AND resolution = 'settled'),
          0
      );

    SELECT RAISE(ABORT, 'admin_action request_id must match channel_open_attempt.request_id')
    WHERE NEW.attempt_id IS NOT NULL
      AND NOT EXISTS (
          SELECT 1 FROM channel_open_attempt
          WHERE id = NEW.attempt_id AND request_id = NEW.request_id
      );

    SELECT RAISE(ABORT, 'acknowledge_channel requires an unknown or sent cancelled attempt')
    WHERE NEW.action = 'acknowledge_channel'
      AND NOT EXISTS (
          SELECT 1 FROM channel_open_attempt
          WHERE id = NEW.attempt_id
            AND (state = 'unknown' OR (state = 'cancelled' AND failure_kind IS NOT NULL))
      );

    SELECT RAISE(ABORT, 'acknowledge_channel refused for a request in a final state')
    WHERE NEW.action = 'acknowledge_channel'
      AND NOT EXISTS (
          SELECT 1 FROM channel_request
          WHERE id = NEW.request_id
            AND state IN ('settled', 'review')
      );

    SELECT RAISE(ABORT, 'mark_attempt_opened requires an unknown or sent cancelled attempt')
    WHERE NEW.action = 'mark_attempt_opened'
      AND NOT EXISTS (
          SELECT 1 FROM channel_open_attempt
          WHERE id = NEW.attempt_id
            AND (state = 'unknown' OR (state = 'cancelled' AND failure_kind IS NOT NULL))
      );

    SELECT RAISE(ABORT, 'mark_attempt_opened requires request in settled state')
    WHERE NEW.action = 'mark_attempt_opened'
      AND NOT EXISTS (
          SELECT 1 FROM channel_request
          WHERE id = NEW.request_id AND state = 'settled'
      );

    SELECT RAISE(ABORT, 'mark_attempt_opened refused while another attempt of the request is active or opened')
    WHERE NEW.action = 'mark_attempt_opened'
      AND EXISTS (
          SELECT 1 FROM channel_open_attempt
          WHERE request_id = NEW.request_id
            AND id != NEW.attempt_id
            AND state IN ('reserved', 'sent', 'unknown', 'opened')
      );

    SELECT RAISE(ABORT, 'mark_attempt_opened refused for a channel already acknowledged for this attempt')
    WHERE NEW.action = 'mark_attempt_opened'
      AND EXISTS (
          SELECT 1 FROM admin_action
          WHERE action = 'acknowledge_channel'
            AND attempt_id = NEW.attempt_id
            AND channel_point = NEW.channel_point
      );

    SELECT RAISE(ABORT, 'cancel_settling_request requires request in settling state')
    WHERE NEW.action = 'cancel_settling_request'
      AND NOT EXISTS (
          SELECT 1 FROM channel_request
          WHERE id = NEW.request_id AND state = 'settling'
      );
END;

CREATE TRIGGER trg_admin_action_no_update
BEFORE UPDATE ON admin_action
BEGIN
    SELECT RAISE(ABORT, 'admin_action rows cannot be updated');
END;

CREATE TRIGGER trg_admin_action_no_delete
BEFORE DELETE ON admin_action
BEGIN
    SELECT RAISE(ABORT, 'admin_action rows cannot be deleted');
END;
