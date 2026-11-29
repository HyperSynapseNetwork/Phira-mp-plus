-- Actor-authoritative event sequence at snapshot time. Older snapshots
-- replayed from the DLQ must not overwrite newer canonical state.
ALTER TABLE mp_room_snapshots ADD COLUMN IF NOT EXISTS room_seq BIGINT NOT NULL DEFAULT 0;
