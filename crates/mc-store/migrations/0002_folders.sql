ALTER TABLE folders ADD COLUMN parent_id TEXT REFERENCES folders(id) ON DELETE SET NULL;
ALTER TABLE folders ADD COLUMN hierarchy_delimiter TEXT CHECK (hierarchy_delimiter IS NULL OR length(hierarchy_delimiter) = 1);
ALTER TABLE folders ADD COLUMN threaded INTEGER NOT NULL DEFAULT 1 CHECK (threaded IN (0, 1));
ALTER TABLE folders ADD COLUMN search_override INTEGER CHECK (search_override IN (0, 1));

UPDATE folders SET search_override = 0 WHERE search_enabled = 0;
CREATE INDEX idx_folders_parent ON folders (account_id, parent_id);

-- Recover native writes across process exits without replaying a remote command.
CREATE TABLE folder_write_intents (
  account_id TEXT PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
  operation_json TEXT NOT NULL CHECK (json_valid(operation_json))
);
