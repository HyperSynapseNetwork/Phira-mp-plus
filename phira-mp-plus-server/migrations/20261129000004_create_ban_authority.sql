-- Ban authority tables: PostgreSQL is the durable source of truth; the
-- extension store remains an in-memory mirror for fast checks.
CREATE TABLE IF NOT EXISTS mp_user_bans (
    user_id    INTEGER PRIMARY KEY,
    reason     TEXT NOT NULL,
    actor      TEXT,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS mp_ip_bans (
    ip         TEXT PRIMARY KEY,
    reason     TEXT NOT NULL,
    actor      TEXT,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);

CREATE TABLE IF NOT EXISTS mp_room_bans (
    room_uuid  TEXT NOT NULL,
    user_id    INTEGER NOT NULL,
    reason     TEXT NOT NULL,
    actor      TEXT,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL,
    PRIMARY KEY (room_uuid, user_id)
);

CREATE TABLE IF NOT EXISTS mp_room_whitelist (
    room_uuid  TEXT NOT NULL,
    user_id    INTEGER NOT NULL,
    created_at BIGINT NOT NULL,
    PRIMARY KEY (room_uuid, user_id)
);
