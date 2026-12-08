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
    updated_at INTEGER NOT NULL
) STRICT;

INSERT INTO box_setting (id, paused, updated_at)
VALUES (1, 0, 0);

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
CREATE INDEX idx_box_payment_state ON box_payment(state);
CREATE INDEX idx_box_payment_expired_updated_at
    ON box_payment(updated_at)
    WHERE state = 'expired';
-- Lets the sum over all credited payments, which every new custodial invoice needs, be
-- read from the index alone.
CREATE INDEX idx_box_payment_credited_msat
    ON box_payment(credited_msat)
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

-- Append-only audit log of money-affecting Lightning Box admin actions.
-- Admin pubkey and name are copied as text (no FK to dunder's admin table).
CREATE TABLE box_admin_action (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    action TEXT NOT NULL
        CHECK (action IN ('credit_payment')),
    payment_id INTEGER NULL
        REFERENCES box_payment(id),
    amount_msat INTEGER NULL
        CHECK (amount_msat IS NULL OR amount_msat >= 0),
    admin_pubkey TEXT NOT NULL
        CHECK (length(admin_pubkey) = 66 AND admin_pubkey = lower(admin_pubkey)
               AND admin_pubkey NOT GLOB '*[^0-9a-f]*' AND instr(admin_pubkey, char(0)) = 0),
    admin_name TEXT NOT NULL
        CHECK (length(trim(admin_name)) > 0 AND instr(admin_name, char(0)) = 0),
    created_at INTEGER NOT NULL,

    CHECK (
        action = 'credit_payment'
        AND payment_id IS NOT NULL
        AND amount_msat IS NOT NULL
    )
) STRICT;

CREATE INDEX idx_box_admin_action_payment_id
    ON box_admin_action(payment_id, id DESC)
    WHERE payment_id IS NOT NULL;
CREATE UNIQUE INDEX idx_box_admin_action_one_credit_per_payment
    ON box_admin_action(payment_id)
    WHERE action = 'credit_payment';

-- A user with a payment cannot be deleted. The foreign key alone does not say that: it is
-- checked when a statement ends, so INSERT OR REPLACE could swap in another user under the
-- same id, and that user would own the payments. REPLACE runs this trigger because Dunder
-- opens the database with recursive_triggers on.
CREATE TRIGGER trg_box_user_before_delete
BEFORE DELETE ON box_user
BEGIN
    SELECT RAISE(ABORT, 'box_user with a payment cannot be deleted')
    WHERE EXISTS (SELECT 1 FROM box_payment WHERE user_id = OLD.id);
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
