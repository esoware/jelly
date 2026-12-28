CREATE TABLE "addresses" (
  id               INTEGER PRIMARY KEY AUTOINCREMENT,
  wallet_id        INTEGER NOT NULL REFERENCES wallets(id) ON DELETE CASCADE,
  chain            TEXT    NOT NULL,
  address          TEXT    NOT NULL,
  key_source       TEXT    NOT NULL CHECK (key_source IN ('derived','imported','subaddress')),
  derivation_path  TEXT,
  vault_entry      TEXT,
  subaddress_major INTEGER CHECK (subaddress_major IS NULL OR subaddress_major >= 0),
  subaddress_minor INTEGER CHECK (subaddress_minor IS NULL OR subaddress_minor >= 0),
  script_kind      TEXT,
  derivation_index INTEGER CHECK (derivation_index IS NULL OR derivation_index >= 0),
  label            TEXT,
  created_at       INTEGER NOT NULL,
  has_unchecked_scripts INTEGER NOT NULL DEFAULT 0 CHECK (has_unchecked_scripts IN (0,1)),
  CHECK (
    (key_source = 'derived'
       AND derivation_path IS NOT NULL AND vault_entry IS NULL
       AND subaddress_major IS NULL AND subaddress_minor IS NULL)
    OR (key_source = 'imported'
       AND vault_entry IS NOT NULL AND derivation_path IS NULL
       AND subaddress_major IS NULL AND subaddress_minor IS NULL)
    OR (key_source = 'subaddress'
       AND subaddress_major IS NOT NULL AND subaddress_minor IS NOT NULL
       AND derivation_path IS NULL AND vault_entry IS NULL)
  ),
  UNIQUE (wallet_id, chain, address)
) STRICT;

CREATE TABLE balances (
  address_id INTEGER NOT NULL REFERENCES addresses(id) ON DELETE CASCADE,
  asset      TEXT    NOT NULL,
  amount     BLOB    NOT NULL CHECK (length(amount) = 16),
  PRIMARY KEY (address_id, asset)
) STRICT, WITHOUT ROWID;

CREATE TABLE "contacts" (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  wallet_id  INTEGER NOT NULL REFERENCES wallets(id) ON DELETE CASCADE,
  chain      TEXT    NOT NULL,
  address    TEXT    NOT NULL,
  reference  TEXT    NOT NULL DEFAULT '',
  name       TEXT    NOT NULL CHECK (length(name) > 0),
  note       TEXT,
  created_at INTEGER NOT NULL,
  UNIQUE (wallet_id, chain, address, reference)
) STRICT;

CREATE TABLE custom_tokens (
  wallet_id INTEGER NOT NULL REFERENCES wallets(id) ON DELETE CASCADE,
  chain     TEXT    NOT NULL,
  contract  TEXT    NOT NULL,
  decimals  INTEGER NOT NULL CHECK (decimals BETWEEN 0 AND 38),
  name      TEXT    NOT NULL CHECK (length(name) > 0),
  symbol    TEXT    NOT NULL CHECK (length(symbol) > 0),
  logo      BLOB,
  color     TEXT
    CHECK (color GLOB '#[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]'),
  CHECK ((logo IS NULL) = (color IS NULL)),
  PRIMARY KEY (wallet_id, chain, contract)
) STRICT;

CREATE TABLE "endpoint_health" (
  chain          TEXT    NOT NULL,
  url            TEXT    NOT NULL,
  score_permille INTEGER NOT NULL CHECK (score_permille BETWEEN 0 AND 1000),
  latency_ms     INTEGER CHECK (latency_ms IS NULL OR latency_ms >= 0),
  last_seen      INTEGER NOT NULL,
  PRIMARY KEY (chain, url)
) STRICT, WITHOUT ROWID;

CREATE TABLE endpoint_overrides (
  chain   TEXT    NOT NULL,
  url     TEXT    NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0,1)),
  pinned  INTEGER NOT NULL DEFAULT 0 CHECK (pinned IN (0,1)),
  PRIMARY KEY (chain, url)
) STRICT, WITHOUT ROWID;

CREATE TABLE held_balances (
  address_id INTEGER NOT NULL REFERENCES addresses(id) ON DELETE CASCADE,
  asset      TEXT    NOT NULL,
  reason     TEXT    NOT NULL,
  amount     BLOB    NOT NULL CHECK (length(amount) = 16),
  PRIMARY KEY (address_id, asset, reason)
) STRICT, WITHOUT ROWID;

CREATE TABLE hidden_assets (
  wallet_id INTEGER NOT NULL REFERENCES wallets(id) ON DELETE CASCADE,
  asset     TEXT    NOT NULL,
  PRIMARY KEY (wallet_id, asset)
) STRICT, WITHOUT ROWID;

CREATE TABLE scan_cursors (
  address_id INTEGER NOT NULL REFERENCES addresses(id) ON DELETE CASCADE,
  namespace  TEXT    NOT NULL,
  cursor     BLOB    NOT NULL,
  PRIMARY KEY (address_id, namespace)
) STRICT, WITHOUT ROWID;

CREATE TABLE tls_pins (
  chain       TEXT    NOT NULL,
  host        TEXT    NOT NULL,
  port        INTEGER NOT NULL CHECK (port BETWEEN 0 AND 65535),
  spki_sha256 BLOB    NOT NULL CHECK (length(spki_sha256) = 32),
  first_seen  INTEGER NOT NULL,
  PRIMARY KEY (chain, host, port)
) STRICT, WITHOUT ROWID;

CREATE TABLE tx_notes (
  wallet_id INTEGER NOT NULL REFERENCES wallets(id) ON DELETE CASCADE,
  chain     TEXT    NOT NULL,
  txid      TEXT    NOT NULL,
  note      TEXT    NOT NULL CHECK (length(note) > 0),
  PRIMARY KEY (wallet_id, chain, txid)
) STRICT, WITHOUT ROWID;

CREATE TABLE txs (
  id           INTEGER PRIMARY KEY,
  wallet_id    INTEGER NOT NULL REFERENCES wallets(id) ON DELETE CASCADE,
  address_id   INTEGER NOT NULL REFERENCES addresses(id) ON DELETE CASCADE,
  chain        TEXT    NOT NULL,
  asset        TEXT    NOT NULL,
  txid         TEXT    NOT NULL,
  direction    TEXT    NOT NULL CHECK (direction IN ('incoming','outgoing','self')),
  outcome      TEXT    NOT NULL CHECK (outcome IN ('success','failed','replaced','unknown')),
  detection    TEXT    NOT NULL CHECK (detection IN ('full','balance_delta')),
  amount       BLOB    NOT NULL CHECK (length(amount) = 16),
  fee          BLOB    CHECK (fee IS NULL OR length(fee) = 16),
  rent         BLOB    CHECK (rent IS NULL OR length(rent) = 16),
  counterparty TEXT,
  pays_for     TEXT,
  height       INTEGER CHECK (height IS NULL OR height >= 0),
  timestamp    INTEGER,
  created_at   INTEGER NOT NULL,
  sort_time    INTEGER NOT NULL GENERATED ALWAYS AS (COALESCE(timestamp, created_at)) STORED, has_stand_in_height INTEGER NOT NULL DEFAULT 0
  CHECK (has_stand_in_height IN (0,1)), replaced_txid TEXT, is_cancel INTEGER NOT NULL DEFAULT 0 CHECK (is_cancel IN (0,1)), reference TEXT, call TEXT,
  UNIQUE (address_id, asset, txid)
) STRICT;

CREATE INDEX idx_txs_chain_txid ON txs (chain, txid);

CREATE INDEX idx_txs_party
  ON txs (wallet_id, lower(substr(counterparty, -4)), counterparty, chain)
  WHERE counterparty IS NOT NULL;

CREATE INDEX idx_txs_pending ON txs (wallet_id, sort_time DESC, id DESC) WHERE height IS NULL;

CREATE INDEX idx_txs_replaced ON txs (wallet_id, chain, replaced_txid)
  WHERE replaced_txid IS NOT NULL;

CREATE INDEX idx_txs_wallet_time ON txs (wallet_id, sort_time DESC, id DESC);

CREATE TABLE wallet_chain_state (
  wallet_id             INTEGER NOT NULL REFERENCES wallets(id) ON DELETE CASCADE,
  chain                 TEXT    NOT NULL,
  enabled               INTEGER NOT NULL DEFAULT 1 CHECK (enabled IN (0,1)),
  poll_secs             INTEGER CHECK (poll_secs IS NULL OR poll_secs > 0),
  restore_height INTEGER CHECK (restore_height IS NULL OR restore_height >= 0),
  tip_height         INTEGER CHECK (tip_height IS NULL OR tip_height >= 0), is_history_complete INTEGER NOT NULL DEFAULT 0
  CHECK (is_history_complete IN (0,1)),
  PRIMARY KEY (wallet_id, chain)
) STRICT, WITHOUT ROWID;

CREATE TABLE wallet_settings (
  wallet_id         INTEGER PRIMARY KEY REFERENCES wallets(id) ON DELETE CASCADE,
  passphrase_policy TEXT    NOT NULL CHECK (passphrase_policy IN ('none','stored','prompt'))) STRICT;

CREATE TABLE wallets (
  id         INTEGER PRIMARY KEY AUTOINCREMENT,
  name       TEXT    NOT NULL,
  created_at INTEGER NOT NULL,
  color      TEXT NOT NULL DEFAULT '#71717a'
    CHECK (color GLOB '#[0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f][0-9a-f]')
, is_backed_up INTEGER NOT NULL DEFAULT 1
  CHECK (is_backed_up IN (0,1))) STRICT;
