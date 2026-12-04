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
    invoice TEXT NULL,
    invoice_amount_msat INTEGER NOT NULL
        CHECK (invoice_amount_msat >= 0),
    fee_msat INTEGER NOT NULL
        CHECK (fee_msat >= 0),
    capacity_sat INTEGER NOT NULL
        CHECK (capacity_sat > 0),
    push_sat INTEGER NOT NULL
        CHECK (push_sat >= 0),
    state TEXT NOT NULL
        CHECK (state IN ('registered', 'settling', 'settled', 'opened', 'cancelled', 'review', 'refunded')),
    amount_paid_msat INTEGER NULL
        CHECK (amount_paid_msat IS NULL OR amount_paid_msat >= 0),
    channel_point TEXT NULL,
    note TEXT NULL,
    created_at INTEGER NOT NULL,
    expires_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    settled_at INTEGER NULL,
    opened_at INTEGER NULL,

    CHECK (push_sat < capacity_sat),
    CHECK (kind != 'purchase' OR push_sat = 0),
    CHECK (state != 'refunded' OR kind = 'purchase')
) STRICT;

CREATE INDEX idx_channel_request_pubkey ON channel_request(pubkey);
CREATE INDEX idx_channel_request_state ON channel_request(state);

CREATE TABLE request_htlc (
    request_id INTEGER NOT NULL
        REFERENCES channel_request(id),
    -- Stored as unsigned 64-bit decimal text because lnd alias channel IDs exceed
    -- SQLite's signed 64-bit INTEGER range.
    chan_id TEXT NOT NULL
        CHECK (length(chan_id) > 0 AND chan_id NOT GLOB '*[^0-9]*'),
    htlc_index TEXT NOT NULL
        CHECK (length(htlc_index) > 0 AND htlc_index NOT GLOB '*[^0-9]*'),
    amount_msat INTEGER NOT NULL
        CHECK (amount_msat >= 0),
    expiry_height INTEGER NOT NULL
        CHECK (expiry_height >= 0),
    resolution TEXT NOT NULL
        CHECK (resolution IN ('pending', 'settled', 'failed')),

    PRIMARY KEY (chan_id, htlc_index)
) STRICT;

CREATE INDEX idx_request_htlc_request_id ON request_htlc(request_id);

CREATE TABLE channel_open_attempt (
    id TEXT PRIMARY KEY
        CHECK (length(id) = 32 AND id = lower(id) AND id NOT GLOB '*[^0-9a-f]*'),
    request_id INTEGER NOT NULL
        REFERENCES channel_request(id),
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
    updated_at INTEGER NOT NULL
) STRICT;

-- At most one active open attempt per wallet pubkey.
CREATE UNIQUE INDEX idx_channel_open_attempt_active_pubkey
    ON channel_open_attempt(pubkey)
    WHERE state IN ('reserved', 'sent', 'unknown');

-- At most one active open attempt per request.
CREATE UNIQUE INDEX idx_channel_open_attempt_active_request
    ON channel_open_attempt(request_id)
    WHERE state IN ('reserved', 'sent', 'unknown');

-- A request is paid out at most once.
CREATE UNIQUE INDEX idx_channel_open_attempt_opened_request
    ON channel_open_attempt(request_id)
    WHERE state = 'opened';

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
