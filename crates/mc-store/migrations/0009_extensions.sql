CREATE TABLE extensions (
    id TEXT PRIMARY KEY,
    manifest_json TEXT NOT NULL CHECK (json_valid(manifest_json)),
    module BLOB NOT NULL CHECK (length(module) BETWEEN 1 AND 4194304),
    module_hash TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 0 CHECK (enabled IN (0, 1)),
    grants_json TEXT NOT NULL DEFAULT '[]' CHECK (json_valid(grants_json)),
    revision TEXT NOT NULL
);
