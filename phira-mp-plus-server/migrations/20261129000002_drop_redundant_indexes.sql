-- The UNIQUE declarations already own these indexes:
--   mp_runtime_telemetry_batches.event_id UNIQUE
--   mp_user_visits.session_id UNIQUE (added later)
-- Keeping separate explicit indexes duplicates write amplification.
DROP INDEX IF EXISTS idx_mp_runtime_telemetry_event_id;
DROP INDEX IF EXISTS idx_mp_user_visits_session;
