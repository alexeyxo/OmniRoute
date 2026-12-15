
CREATE TABLE IF NOT EXISTS files (
  id TEXT PRIMARY KEY,
  bytes INTEGER NOT NULL,
  created_at INTEGER NOT NULL,
  filename TEXT NOT NULL,
  purpose TEXT NOT NULL,
  content BLOB,
  mime_type TEXT,
  api_key_id TEXT,
  deleted_at INTEGER,
  expires_at INTEGER
);
CREATE INDEX IF NOT EXISTS idx_files_api_key ON files(api_key_id);

CREATE TABLE IF NOT EXISTS batches (
  id TEXT PRIMARY KEY,
  endpoint TEXT NOT NULL,
  completion_window TEXT NOT NULL,
  status TEXT NOT NULL,
  input_file_id TEXT NOT NULL,
  output_file_id TEXT,
  error_file_id TEXT,
  created_at INTEGER NOT NULL,
  in_progress_at INTEGER,
  expires_at INTEGER,
  finalizing_at INTEGER,
  completed_at INTEGER,
  failed_at INTEGER,
  expired_at INTEGER,
  cancelling_at INTEGER,
  cancelled_at INTEGER,
  request_counts_total INTEGER DEFAULT 0,
  request_counts_completed INTEGER DEFAULT 0,
  request_counts_failed INTEGER DEFAULT 0,
  metadata TEXT,
  api_key_id TEXT,
  errors TEXT,
  model TEXT,
  usage TEXT,
  output_expires_after_seconds INTEGER,
  output_expires_after_anchor TEXT,
  FOREIGN KEY(input_file_id) REFERENCES files(id),
  FOREIGN KEY(output_file_id) REFERENCES files(id),
  FOREIGN KEY(error_file_id) REFERENCES files(id)
);
CREATE INDEX IF NOT EXISTS idx_batches_api_key ON batches(api_key_id);
CREATE INDEX IF NOT EXISTS idx_batches_status ON batches(status);


CREATE TABLE IF NOT EXISTS batch_item_checkpoints (
  batch_id TEXT NOT NULL,
  line_number INTEGER NOT NULL,
  custom_id TEXT,
  status TEXT NOT NULL CHECK(status IN ('pending', 'processing', 'completed', 'errored')),
  result_json TEXT,
  error_json TEXT,
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  PRIMARY KEY (batch_id, line_number),
  FOREIGN KEY(batch_id) REFERENCES batches(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_batch_item_checkpoints_batch_status
  ON batch_item_checkpoints(batch_id, status);

CREATE INDEX IF NOT EXISTS files_order ON files(created_at, id) WHERE deleted_at IS NULL;
CREATE INDEX IF NOT EXISTS batches_order ON batches(created_at, id);
CREATE INDEX IF NOT EXISTS batches_input ON batches(input_file_id);
CREATE INDEX IF NOT EXISTS batches_output ON batches(output_file_id);
CREATE INDEX IF NOT EXISTS batches_error ON batches(error_file_id);
