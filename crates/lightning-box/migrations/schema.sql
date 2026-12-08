-- Lightning Box schema (applied as part of Dunder's migration 1).
-- Units:
--   *_at: integer Unix timestamp in seconds (UTC)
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
