-- Lightning Box schema (applied as part of Dunder's migration 1).
-- Units:
--   *_msat: integer millisatoshi (Lightning payment amounts and credited balances)
--   *_at:   integer Unix timestamp in seconds (UTC)
--
-- These tables reference no table of the `dunder` crate.

-- SQLite's length() and GLOB stop at a NUL character, so each text CHECK also looks for one
-- with instr(): a valid value followed by a NUL and more text is refused. (Comparing the
-- length in bytes would do the same in UTF-8 only; a database can also be UTF-16.)
CREATE TABLE box_user (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    alias TEXT NOT NULL UNIQUE
        CHECK (length(alias) BETWEEN 4 AND 16 AND alias = lower(alias) AND alias NOT GLOB '*[^0-9a-z]*'
               AND instr(alias, char(0)) = 0),
    pubkey TEXT NOT NULL UNIQUE
        CHECK (length(pubkey) = 66 AND pubkey = lower(pubkey) AND pubkey NOT GLOB '*[^0-9a-f]*'
               AND instr(pubkey, char(0)) = 0),
    pay_id TEXT NOT NULL UNIQUE
        CHECK (length(pay_id) = 32 AND pay_id = lower(pay_id) AND pay_id NOT GLOB '*[^0-9a-f]*'
               AND instr(pay_id, char(0)) = 0),
    blocked INTEGER NOT NULL DEFAULT 0
        CHECK (blocked IN (0, 1)),
    created_at INTEGER NOT NULL
) STRICT;

CREATE INDEX idx_box_user_created_at ON box_user(created_at);

-- A user's row id, alias, public key, pay id and creation timestamp are fixed at registration.
-- Compared on every update rather than with UPDATE OF: SQLite's rowid aliases
-- (rowid, oid, _rowid_) would otherwise change `id` without firing the trigger.
CREATE TRIGGER trg_box_user_identity_is_fixed
BEFORE UPDATE ON box_user
BEGIN
    SELECT RAISE(ABORT, 'box_user id, alias, pubkey, pay_id and created_at cannot change')
    WHERE NEW.id IS NOT OLD.id
       OR NEW.alias IS NOT OLD.alias
       OR NEW.pubkey IS NOT OLD.pubkey
       OR NEW.pay_id IS NOT OLD.pay_id
       OR NEW.created_at IS NOT OLD.created_at;
END;

-- Singleton row holding operator-toggled Lightning Box runtime settings.
CREATE TABLE box_setting (
    id INTEGER PRIMARY KEY
        CHECK (id = 1),
    paused INTEGER NOT NULL
        CHECK (paused IN (0, 1)),
    withdrawals_paused INTEGER NOT NULL
        CHECK (withdrawals_paused IN (0, 1)),
    updated_at INTEGER NOT NULL
) STRICT;

INSERT INTO box_setting (id, paused, withdrawals_paused, updated_at)
VALUES (1, 0, 0, 0);

CREATE TRIGGER trg_box_setting_no_delete
BEFORE DELETE ON box_setting
BEGIN
    SELECT RAISE(ABORT, 'box_setting row cannot be deleted');
END;

CREATE TABLE box_payment (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL
        REFERENCES box_user(id),
    payment_hash TEXT NOT NULL UNIQUE
        CHECK (length(payment_hash) = 64 AND payment_hash = lower(payment_hash)
               AND payment_hash NOT GLOB '*[^0-9a-f]*' AND instr(payment_hash, char(0)) = 0),
    amount_msat INTEGER NOT NULL
        CHECK (amount_msat > 0),
    comment TEXT NULL
        CHECK (comment IS NULL OR (length(comment) <= 144 AND instr(comment, char(0)) = 0)),
    state TEXT NOT NULL
        CHECK (state IN ('unpaid', 'settled', 'credited', 'review', 'expired')),
    payment_request TEXT NULL
        CHECK (payment_request IS NULL OR (length(trim(payment_request)) > 0
               AND instr(payment_request, char(0)) = 0)),
    lnd_add_index INTEGER NULL
        CHECK (lnd_add_index IS NULL OR lnd_add_index > 0),
    expires_at INTEGER NOT NULL,
    credited_msat INTEGER NULL
        CHECK (credited_msat IS NULL OR credited_msat >= 0),
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,

    CHECK ((payment_request IS NULL) = (lnd_add_index IS NULL)),
    CHECK ((state = 'credited') = (credited_msat IS NOT NULL))
) STRICT;

CREATE INDEX idx_box_payment_user_id_state ON box_payment(user_id, state);
CREATE INDEX idx_box_payment_user_id_id ON box_payment(user_id, id DESC);
-- With id second, so that the admin's list of the payments in one state is read newest first
-- without sorting; with credited_msat, so that the sum over all credited payments, which
-- every new custodial invoice needs, is read from the index alone.
CREATE INDEX idx_box_payment_state ON box_payment(state, id, credited_msat);
CREATE INDEX idx_box_payment_expired_updated_at
    ON box_payment(updated_at)
    WHERE state = 'expired';
CREATE INDEX idx_box_payment_credited_updated_at
    ON box_payment(updated_at, credited_msat)
    WHERE state = 'credited';

CREATE TABLE box_payment_htlc (
    payment_id INTEGER NOT NULL
        REFERENCES box_payment(id),
    -- Stored as unsigned 64-bit decimal text because lnd alias channel IDs exceed
    -- SQLite's signed 64-bit INTEGER range.
    -- One spelling per number (no leading zero), so that the primary key below cannot hold
    -- the same HTLC twice.
    chan_id TEXT NOT NULL
        CHECK (length(chan_id) BETWEEN 1 AND 20 AND chan_id NOT GLOB '*[^0-9]*'
               AND (chan_id = '0' OR chan_id NOT GLOB '0*')
               AND instr(chan_id, char(0)) = 0),
    htlc_index TEXT NOT NULL
        CHECK (length(htlc_index) BETWEEN 1 AND 20 AND htlc_index NOT GLOB '*[^0-9]*'
               AND (htlc_index = '0' OR htlc_index NOT GLOB '0*')
               AND instr(htlc_index, char(0)) = 0),
    amount_msat INTEGER NOT NULL
        CHECK (amount_msat >= 0),
    resolution TEXT NOT NULL
        CHECK (resolution IN ('pending', 'settled', 'failed')),
    -- How lnd says the part became final: 1 in the channel, 0 on-chain. Set with the resolution.
    offchain INTEGER NULL
        CHECK (offchain IS NULL OR offchain IN (0, 1)),

    PRIMARY KEY (chan_id, htlc_index),
    CHECK ((resolution = 'pending') = (offchain IS NULL))
) STRICT;

CREATE INDEX idx_box_payment_htlc_payment_id_resolution
    ON box_payment_htlc(payment_id, resolution);

CREATE TABLE box_withdrawal (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL
        REFERENCES box_user(id),
    payment_hash TEXT NOT NULL UNIQUE
        CHECK (length(payment_hash) = 64 AND payment_hash = lower(payment_hash)
               AND payment_hash NOT GLOB '*[^0-9a-f]*' AND instr(payment_hash, char(0)) = 0),
    payment_request TEXT NOT NULL
        CHECK (length(payment_request) BETWEEN 1 AND 2048
               AND payment_request = lower(payment_request)
               AND payment_request NOT GLOB '*[^0-9a-z]*'
               AND instr(payment_request, char(0)) = 0),
    amount_msat INTEGER NOT NULL
        CHECK (amount_msat > 0),
    state TEXT NOT NULL
        CHECK (state IN ('reserved', 'sent', 'unknown', 'paid', 'failed')),
    failure TEXT NULL
        CHECK (failure IS NULL OR failure IN ('not_sent', 'lnd_failed', 'admin')),
    lnd_failure_reason TEXT NULL
        CHECK (lnd_failure_reason IS NULL OR lnd_failure_reason IN (
            'FAILURE_REASON_TIMEOUT',
            'FAILURE_REASON_NO_ROUTE',
            'FAILURE_REASON_ERROR',
            'FAILURE_REASON_INCORRECT_PAYMENT_DETAILS',
            'FAILURE_REASON_INSUFFICIENT_BALANCE',
            'FAILURE_REASON_CANCELED'
        )),
    expires_at INTEGER NOT NULL,
    unknown_since INTEGER NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,

    CHECK ((state = 'failed') = (failure IS NOT NULL)),
    CHECK ((failure IS 'lnd_failed') = (lnd_failure_reason IS NOT NULL)),
    CHECK (state != 'unknown' OR unknown_since IS NOT NULL),
    CHECK (state NOT IN ('reserved', 'sent') OR unknown_since IS NULL),
    CHECK (failure IS NOT 'not_sent' OR unknown_since IS NULL),
    CHECK (failure IS NOT 'admin' OR unknown_since IS NOT NULL)
) STRICT;

-- At most one withdrawal per user in progress (`reserved`, `sent`, or `unknown`).
CREATE UNIQUE INDEX idx_box_withdrawal_one_active_per_user
    ON box_withdrawal(user_id)
    WHERE state IN ('reserved', 'sent', 'unknown');
CREATE INDEX idx_box_withdrawal_user_id_state
    ON box_withdrawal(user_id, state);
CREATE INDEX idx_box_withdrawal_user_id_id
    ON box_withdrawal(user_id, id DESC);
CREATE INDEX idx_box_withdrawal_state
    ON box_withdrawal(state);
CREATE INDEX idx_box_withdrawal_paid_updated_at
    ON box_withdrawal(updated_at, amount_msat)
    WHERE state = 'paid';

-- Append-only audit log of Lightning Box admin actions.
-- Admin pubkey/name and (for user actions) user pubkey/alias are copied as text (no FK to
-- dunder's admin table, and no FK to box_user because a removed user's row is gone).
--
-- The checks below fix each kind's shape. For the two kinds that move money (credit_payment
-- and fail_withdrawal), triggers also tie the row to the change: the change cannot happen
-- without the row, and the row cannot be written unless the change is allowed at that moment.
-- For the other kinds (the switches and the user actions) the row is a record only: the admin
-- API writes it in the same transaction as the change, and nothing in the schema stops a row
-- without a change.
CREATE TABLE box_admin_action (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    action TEXT NOT NULL
        CHECK (action IN (
            'pause',
            'resume',
            'pause_withdrawals',
            'resume_withdrawals',
            'block_user',
            'unblock_user',
            'remove_user',
            'credit_payment',
            'fail_withdrawal'
        )),
    user_pubkey TEXT NULL
        CHECK (user_pubkey IS NULL OR (
            length(user_pubkey) = 66 AND user_pubkey = lower(user_pubkey)
            AND user_pubkey NOT GLOB '*[^0-9a-f]*' AND instr(user_pubkey, char(0)) = 0
        )),
    user_alias TEXT NULL
        CHECK (user_alias IS NULL OR (
            length(user_alias) BETWEEN 4 AND 16 AND user_alias = lower(user_alias)
            AND user_alias NOT GLOB '*[^0-9a-z]*' AND instr(user_alias, char(0)) = 0
        )),
    payment_id INTEGER NULL
        REFERENCES box_payment(id),
    withdrawal_id INTEGER NULL
        REFERENCES box_withdrawal(id),
    amount_msat INTEGER NULL
        CHECK (amount_msat IS NULL OR amount_msat >= 0),
    lnd_restarted INTEGER NULL
        CHECK (lnd_restarted IS NULL OR lnd_restarted = 1),
    history_intact INTEGER NULL
        CHECK (history_intact IS NULL OR history_intact = 1),
    note TEXT NULL
        CHECK (note IS NULL OR (
            length(trim(note)) > 0
            AND length(CAST(note AS BLOB)) <= 500
            AND instr(note, char(0)) = 0
        )),
    admin_pubkey TEXT NOT NULL
        CHECK (length(admin_pubkey) = 66 AND admin_pubkey = lower(admin_pubkey)
               AND admin_pubkey NOT GLOB '*[^0-9a-f]*' AND instr(admin_pubkey, char(0)) = 0),
    admin_name TEXT NOT NULL
        CHECK (length(trim(admin_name)) > 0 AND instr(admin_name, char(0)) = 0),
    created_at INTEGER NOT NULL,

    CHECK (
        (
            action IN ('pause', 'resume', 'pause_withdrawals', 'resume_withdrawals')
            AND user_pubkey IS NULL
            AND user_alias IS NULL
            AND payment_id IS NULL
            AND withdrawal_id IS NULL
            AND amount_msat IS NULL
            AND lnd_restarted IS NULL
            AND history_intact IS NULL
        )
        OR (
            action IN ('block_user', 'unblock_user', 'remove_user')
            AND user_pubkey IS NOT NULL
            AND user_alias IS NOT NULL
            AND payment_id IS NULL
            AND withdrawal_id IS NULL
            AND amount_msat IS NULL
            AND lnd_restarted IS NULL
            AND history_intact IS NULL
        )
        OR (
            action = 'credit_payment'
            AND user_pubkey IS NULL
            AND user_alias IS NULL
            AND payment_id IS NOT NULL
            AND withdrawal_id IS NULL
            AND amount_msat IS NOT NULL
            AND lnd_restarted IS NULL
            AND history_intact IS NULL
            AND note IS NOT NULL
        )
        OR (
            action = 'fail_withdrawal'
            AND user_pubkey IS NULL
            AND user_alias IS NULL
            AND payment_id IS NULL
            AND withdrawal_id IS NOT NULL
            AND amount_msat IS NULL
            AND lnd_restarted IS 1
            AND history_intact IS 1
            AND note IS NOT NULL
        )
    )
) STRICT;

CREATE INDEX idx_box_admin_action_payment_id
    ON box_admin_action(payment_id, id DESC)
    WHERE payment_id IS NOT NULL;
CREATE UNIQUE INDEX idx_box_admin_action_one_credit_per_payment
    ON box_admin_action(payment_id)
    WHERE action = 'credit_payment';
CREATE INDEX idx_box_admin_action_withdrawal_id
    ON box_admin_action(withdrawal_id, id DESC)
    WHERE withdrawal_id IS NOT NULL;
CREATE UNIQUE INDEX idx_box_admin_action_one_fail_per_withdrawal
    ON box_admin_action(withdrawal_id)
    WHERE action = 'fail_withdrawal';

-- A user with a payment or a withdrawal cannot be deleted. The foreign key alone does not
-- say that: it is checked when a statement ends, so INSERT OR REPLACE could swap in another
-- user under the same id, and that user would own the payments and withdrawals. REPLACE runs
-- this trigger because Dunder opens the database with recursive_triggers on.
CREATE TRIGGER trg_box_user_before_delete
BEFORE DELETE ON box_user
BEGIN
    SELECT RAISE(ABORT, 'box_user with a payment or withdrawal cannot be deleted')
    WHERE EXISTS (SELECT 1 FROM box_payment WHERE user_id = OLD.id)
       OR EXISTS (SELECT 1 FROM box_withdrawal WHERE user_id = OLD.id);
END;

CREATE TRIGGER trg_box_payment_before_insert
BEFORE INSERT ON box_payment
BEGIN
    SELECT RAISE(ABORT, 'box_payment must start in unpaid state')
    WHERE NEW.state != 'unpaid';
END;

-- Terms and identity of a payment never change; payment_request and lnd_add_index can be
-- set once while unpaid; credited_msat cannot change once set; final rows never change.
CREATE TRIGGER trg_box_payment_terms_are_fixed
BEFORE UPDATE ON box_payment
BEGIN
    SELECT RAISE(ABORT, 'final box_payment cannot be modified')
    WHERE OLD.state IN ('credited', 'expired');

    -- Compared on every update rather than with UPDATE OF: SQLite's rowid aliases
    -- (rowid, oid, _rowid_) would otherwise change `id` without firing the trigger.
    SELECT RAISE(ABORT, 'box_payment identity and terms cannot change')
    WHERE NEW.id IS NOT OLD.id
       OR NEW.user_id IS NOT OLD.user_id
       OR NEW.payment_hash IS NOT OLD.payment_hash
       OR NEW.amount_msat IS NOT OLD.amount_msat
       OR NEW.comment IS NOT OLD.comment
       OR NEW.expires_at IS NOT OLD.expires_at
       OR NEW.created_at IS NOT OLD.created_at;

    SELECT RAISE(ABORT, 'box_payment payment_request and lnd_add_index cannot change once set')
    WHERE (OLD.payment_request IS NOT NULL AND NEW.payment_request IS NOT OLD.payment_request)
       OR (OLD.lnd_add_index IS NOT NULL AND NEW.lnd_add_index IS NOT OLD.lnd_add_index);

    SELECT RAISE(ABORT, 'box_payment payment_request and lnd_add_index can only be set while unpaid')
    WHERE (NEW.payment_request IS NOT OLD.payment_request
           OR NEW.lnd_add_index IS NOT OLD.lnd_add_index)
      AND (OLD.state != 'unpaid' OR NEW.state != 'unpaid');

    SELECT RAISE(ABORT, 'box_payment credited_msat cannot change once set')
    WHERE OLD.credited_msat IS NOT NULL AND NEW.credited_msat IS NOT OLD.credited_msat;
END;

CREATE TRIGGER trg_box_payment_state_transition
BEFORE UPDATE OF state ON box_payment
BEGIN
    SELECT RAISE(ABORT, 'disallowed box_payment state transition')
    WHERE NOT (
        (OLD.state = 'unpaid' AND NEW.state IN ('settled', 'expired'))
        OR (OLD.state = 'settled' AND NEW.state IN ('credited', 'review'))
        OR (OLD.state = 'review' AND NEW.state = 'credited')
    );

    -- A pending part is not 'settled', so this refuses it as well.
    SELECT RAISE(ABORT, 'box_payment cannot become credited unless every part settled off-chain')
    WHERE OLD.state = 'settled'
      AND NEW.state = 'credited'
      AND EXISTS (
          SELECT 1 FROM box_payment_htlc
          WHERE payment_id = OLD.id
            AND (resolution != 'settled' OR offchain != 1)
      );

    -- With no part recorded the sum is NULL, which no credited_msat equals: a payment
    -- without parts cannot be credited.
    SELECT RAISE(ABORT, 'box_payment credited_msat must equal the sum of its payment parts')
    WHERE OLD.state = 'settled'
      AND NEW.state = 'credited'
      AND NEW.credited_msat IS NOT (
          SELECT SUM(amount_msat) FROM box_payment_htlc
          WHERE payment_id = OLD.id
      );

    SELECT RAISE(ABORT, 'box_payment in review cannot become credited while a payment part is pending')
    WHERE OLD.state = 'review'
      AND NEW.state = 'credited'
      AND EXISTS (
          SELECT 1 FROM box_payment_htlc
          WHERE payment_id = OLD.id
            AND resolution = 'pending'
      );

    SELECT RAISE(ABORT, 'box_payment in review cannot become credited without a matching credit_payment action')
    WHERE OLD.state = 'review'
      AND NEW.state = 'credited'
      AND NOT EXISTS (
          SELECT 1 FROM box_admin_action
          WHERE payment_id = OLD.id
            AND action = 'credit_payment'
            AND amount_msat = NEW.credited_msat
            AND amount_msat >= 0
            AND amount_msat <= COALESCE(
                (SELECT SUM(amount_msat) FROM box_payment_htlc
                 WHERE payment_id = OLD.id AND resolution = 'settled'),
                0
            )
      );
END;

CREATE TRIGGER trg_box_payment_before_delete
BEFORE DELETE ON box_payment
BEGIN
    SELECT RAISE(ABORT, 'only expired box_payment rows can be deleted')
    WHERE OLD.state != 'expired';
END;

-- A payment part is only recorded for a settled payment and always starts as pending.
CREATE TRIGGER trg_box_payment_htlc_before_insert
BEFORE INSERT ON box_payment_htlc
BEGIN
    SELECT RAISE(ABORT, 'box_payment_htlc must start in pending resolution')
    WHERE NEW.resolution != 'pending';

    SELECT RAISE(ABORT, 'box_payment_htlc requires payment in settled state')
    WHERE NOT EXISTS (
        SELECT 1 FROM box_payment
        WHERE id = NEW.payment_id AND state = 'settled'
    );
END;

-- A payment part keeps its payment, channel, HTLC index and amount, and its resolution
-- only moves from pending to settled or failed.
CREATE TRIGGER trg_box_payment_htlc_before_update
BEFORE UPDATE ON box_payment_htlc
BEGIN
    SELECT RAISE(ABORT, 'box_payment_htlc identity and terms cannot change')
    WHERE NEW.payment_id IS NOT OLD.payment_id
       OR NEW.chan_id IS NOT OLD.chan_id
       OR NEW.htlc_index IS NOT OLD.htlc_index
       OR NEW.amount_msat IS NOT OLD.amount_msat;

    SELECT RAISE(ABORT, 'disallowed box_payment_htlc resolution transition')
    WHERE NOT (
        OLD.resolution = 'pending'
        AND NEW.resolution IN ('settled', 'failed')
    );
END;

CREATE TRIGGER trg_box_payment_htlc_no_delete
BEFORE DELETE ON box_payment_htlc
BEGIN
    SELECT RAISE(ABORT, 'box_payment_htlc rows cannot be deleted');
END;

CREATE TRIGGER trg_box_withdrawal_before_insert
BEFORE INSERT ON box_withdrawal
BEGIN
    SELECT RAISE(ABORT, 'box_withdrawal must start in reserved state')
    WHERE NEW.state != 'reserved';

    SELECT RAISE(ABORT, 'box_withdrawal cannot be inserted while withdrawals are paused')
    WHERE NOT EXISTS (
        SELECT 1 FROM box_setting
        WHERE id = 1 AND withdrawals_paused = 0
    );

    SELECT RAISE(ABORT, 'box_withdrawal amount_msat exceeds user balance')
    WHERE NEW.amount_msat > (
        COALESCE(
            (SELECT SUM(credited_msat) FROM box_payment
             WHERE user_id = NEW.user_id AND state = 'credited'),
            0
        )
        - COALESCE(
            (SELECT SUM(amount_msat) FROM box_withdrawal
             WHERE user_id = NEW.user_id AND state IN ('reserved', 'sent', 'unknown', 'paid')),
            0
        )
    );
END;

-- Identity and terms of a withdrawal never change; unknown_since is set only on the
-- first move to unknown and never changes thereafter; final rows never change.
CREATE TRIGGER trg_box_withdrawal_terms_are_fixed
BEFORE UPDATE ON box_withdrawal
BEGIN
    SELECT RAISE(ABORT, 'final box_withdrawal cannot be modified')
    WHERE OLD.state IN ('paid', 'failed');

    -- Compared on every update rather than with UPDATE OF: SQLite's rowid aliases
    -- (rowid, oid, _rowid_) would otherwise change `id` without firing the trigger.
    SELECT RAISE(ABORT, 'box_withdrawal identity and terms cannot change')
    WHERE NEW.id IS NOT OLD.id
       OR NEW.user_id IS NOT OLD.user_id
       OR NEW.payment_hash IS NOT OLD.payment_hash
       OR NEW.payment_request IS NOT OLD.payment_request
       OR NEW.amount_msat IS NOT OLD.amount_msat
       OR NEW.expires_at IS NOT OLD.expires_at
       OR NEW.created_at IS NOT OLD.created_at;

    SELECT RAISE(ABORT, 'box_withdrawal unknown_since cannot change once set')
    WHERE OLD.unknown_since IS NOT NULL
      AND NEW.unknown_since IS NOT OLD.unknown_since;

    SELECT RAISE(ABORT, 'box_withdrawal unknown_since can only be set when moving to unknown')
    WHERE OLD.unknown_since IS NULL
      AND NEW.unknown_since IS NOT NULL
      AND NEW.state != 'unknown';
END;

CREATE TRIGGER trg_box_withdrawal_state_transition
BEFORE UPDATE OF state ON box_withdrawal
BEGIN
    SELECT RAISE(ABORT, 'disallowed box_withdrawal state transition')
    WHERE NOT (
        (OLD.state = 'reserved' AND NEW.state IN ('sent', 'failed'))
        OR (OLD.state = 'sent' AND NEW.state IN ('paid', 'failed', 'unknown'))
        OR (OLD.state = 'unknown' AND NEW.state IN ('paid', 'failed'))
    );

    SELECT RAISE(ABORT, 'box_withdrawal cannot move to sent while withdrawals are paused')
    WHERE NEW.state = 'sent'
      AND NOT EXISTS (
          SELECT 1 FROM box_setting
          WHERE id = 1 AND withdrawals_paused = 0
      );

    SELECT RAISE(ABORT, 'not_sent failure is only allowed from reserved state')
    WHERE NEW.state = 'failed'
      AND NEW.failure = 'not_sent'
      AND OLD.state != 'reserved';

    SELECT RAISE(ABORT, 'lnd_failed failure is only allowed from sent or unknown state')
    WHERE NEW.state = 'failed'
      AND NEW.failure = 'lnd_failed'
      AND OLD.state NOT IN ('sent', 'unknown');

    SELECT RAISE(ABORT, 'admin failure is only allowed from unknown state')
    WHERE NEW.state = 'failed'
      AND NEW.failure = 'admin'
      AND OLD.state != 'unknown';

    SELECT RAISE(ABORT, 'admin failure requires a matching fail_withdrawal action')
    WHERE NEW.state = 'failed'
      AND NEW.failure = 'admin'
      AND NOT EXISTS (
          SELECT 1 FROM box_admin_action
          WHERE withdrawal_id = OLD.id
            AND action = 'fail_withdrawal'
            AND lnd_restarted = 1
            AND history_intact = 1
      );
END;

CREATE TRIGGER trg_box_withdrawal_no_delete
BEFORE DELETE ON box_withdrawal
BEGIN
    SELECT RAISE(ABORT, 'box_withdrawal rows cannot be deleted');
END;

CREATE TRIGGER trg_box_admin_action_before_insert
BEFORE INSERT ON box_admin_action
BEGIN
    SELECT RAISE(ABORT, 'credit_payment action requires payment in review state')
    WHERE NEW.action = 'credit_payment'
      AND NOT EXISTS (
          SELECT 1 FROM box_payment
          WHERE id = NEW.payment_id AND state = 'review'
      );

    SELECT RAISE(ABORT, 'credit_payment action refused while a payment part is pending')
    WHERE NEW.action = 'credit_payment'
      AND EXISTS (
          SELECT 1 FROM box_payment_htlc
          WHERE payment_id = NEW.payment_id
            AND resolution = 'pending'
      );

    SELECT RAISE(ABORT, 'credit_payment amount_msat exceeds settled payment parts')
    WHERE NEW.action = 'credit_payment'
      AND NEW.amount_msat > COALESCE(
          (SELECT SUM(amount_msat) FROM box_payment_htlc
           WHERE payment_id = NEW.payment_id AND resolution = 'settled'),
          0
      );

    -- 600 seconds after the invoice expired: before that lnd could still start the payment.
    SELECT RAISE(ABORT, 'fail_withdrawal action requires an unknown withdrawal whose invoice expired 10 minutes ago')
    WHERE NEW.action = 'fail_withdrawal'
      AND NOT EXISTS (
          SELECT 1 FROM box_withdrawal
          WHERE id = NEW.withdrawal_id
            AND state = 'unknown'
            AND expires_at <= NEW.created_at - 600
      );
END;

CREATE TRIGGER trg_box_admin_action_no_update
BEFORE UPDATE ON box_admin_action
BEGIN
    SELECT RAISE(ABORT, 'box_admin_action rows cannot be updated');
END;

CREATE TRIGGER trg_box_admin_action_no_delete
BEFORE DELETE ON box_admin_action
BEGIN
    SELECT RAISE(ABORT, 'box_admin_action rows cannot be deleted');
END;
