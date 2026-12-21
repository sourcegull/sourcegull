-- A discovery sync may acknowledge only the request it started with.
ALTER TABLE external_services ADD COLUMN full_sync_requested_at timestamptz;
