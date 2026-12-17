-- Optional integrations: Google Calendar sync and location reminders.

ALTER TABLE chores ADD COLUMN external_source TEXT;
ALTER TABLE chores ADD COLUMN external_calendar_event_id TEXT;
ALTER TABLE chores ADD COLUMN external_calendar_id TEXT;

CREATE TABLE IF NOT EXISTS calendar_integrations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL,
    circle_id INTEGER NOT NULL DEFAULT 0,
    provider TEXT NOT NULL DEFAULT 'google',
    refresh_token TEXT NOT NULL DEFAULT '',
    access_token TEXT NOT NULL DEFAULT '',
    token_expires_at DATETIME,
    calendar_id TEXT NOT NULL DEFAULT 'primary',
    sync_token TEXT,
    last_sync_at DATETIME,
    is_active INTEGER NOT NULL DEFAULT 1,
    created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE (user_id, provider)
);
CREATE INDEX IF NOT EXISTS idx_calendar_integrations_user ON calendar_integrations(user_id);

CREATE TABLE IF NOT EXISTS chore_locations (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    chore_id INTEGER NOT NULL,
    circle_id INTEGER NOT NULL DEFAULT 0,
    user_id INTEGER NOT NULL DEFAULT 0,
    name TEXT NOT NULL DEFAULT '',
    latitude REAL NOT NULL DEFAULT 0,
    longitude REAL NOT NULL DEFAULT 0,
    radius_m INTEGER NOT NULL DEFAULT 200,
    trigger_on_arrive INTEGER NOT NULL DEFAULT 1,
    trigger_on_leave INTEGER NOT NULL DEFAULT 0,
    is_active INTEGER NOT NULL DEFAULT 1,
    created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
);
CREATE INDEX IF NOT EXISTS idx_chore_locations_chore ON chore_locations(chore_id);
CREATE INDEX IF NOT EXISTS idx_chore_locations_circle ON chore_locations(circle_id);
