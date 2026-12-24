-- shared_057.sql
--
-- items.id=1038 (decisions.id=1015): each account's public identity key and its
-- signed current sharing key, so that another account on this computer can read
-- them while the owner is signed out.
--
-- PUBLIC KEYS ONLY, and this file can be edited without a password: a reader
-- trusts a row only after comparing the identity key with a code a person
-- typed in, and the sharing key only with that identity's signature.

CREATE TABLE IF NOT EXISTS identity_public_keys (
    user_id                 TEXT PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
    identity_public_key_hex TEXT NOT NULL,
    sharing_public_key_hex  TEXT NOT NULL,
    sharing_key_epoch       INTEGER NOT NULL,
    signature_hex           TEXT NOT NULL,
    updated_at              TEXT NOT NULL
);

INSERT OR IGNORE INTO schema_version (version, applied_at, description)
VALUES (57, datetime('now'),
    'items.id=1038 (decisions.id=1015): identity_public_keys');
