CREATE TABLE message_keys (
    scheme TEXT NOT NULL CHECK (scheme IN ('pgp', 'smime')),
    id TEXT NOT NULL,
    view_json TEXT NOT NULL CHECK (json_valid(view_json)),
    public_material BLOB NOT NULL,
    private_ciphertext TEXT,
    needs_passphrase INTEGER NOT NULL DEFAULT 0 CHECK (needs_passphrase IN (0, 1)),
    PRIMARY KEY (scheme, id)
) STRICT;
