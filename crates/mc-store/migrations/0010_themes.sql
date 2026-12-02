CREATE TABLE themes (
    id TEXT PRIMARY KEY CHECK(id <> 'default'),
    manifest TEXT NOT NULL CHECK(json_valid(manifest)),
    awaiting_selection INTEGER NOT NULL DEFAULT 0 CHECK(awaiting_selection IN (0, 1))
) STRICT;
