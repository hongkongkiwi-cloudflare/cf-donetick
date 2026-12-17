-- Migration for existing D1 databases: adds Todoist-style task fields and tables.
-- Apply once with: wrangler d1 execute donetick --file=migrations/001_todoist_features.sql --remote

ALTER TABLE chores ADD COLUMN start_date DATETIME;
ALTER TABLE chores ADD COLUMN deadline DATETIME;
ALTER TABLE chores ADD COLUMN duration_minutes INTEGER;
ALTER TABLE chores ADD COLUMN is_inbox INTEGER NOT NULL DEFAULT 0;
ALTER TABLE chores ADD COLUMN sort_order INTEGER NOT NULL DEFAULT 0;
ALTER TABLE chores ADD COLUMN completed_at DATETIME;

ALTER TABLE filters ADD COLUMN query TEXT;

CREATE TABLE IF NOT EXISTS chore_reminders (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    chore_id INTEGER NOT NULL,
    circle_id INTEGER NOT NULL DEFAULT 0,
    user_id INTEGER NOT NULL DEFAULT 0,
    remind_at DATETIME,
    relative_minutes INTEGER,
    type TEXT NOT NULL DEFAULT 'notification',
    is_sent INTEGER NOT NULL DEFAULT 0,
    created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
);
CREATE INDEX IF NOT EXISTS idx_chore_reminders_chore_id ON chore_reminders(chore_id);
CREATE INDEX IF NOT EXISTS idx_chore_reminders_remind_at ON chore_reminders(is_sent, remind_at);

CREATE TABLE IF NOT EXISTS chore_comments (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    chore_id INTEGER NOT NULL,
    circle_id INTEGER NOT NULL DEFAULT 0,
    user_id INTEGER NOT NULL DEFAULT 0,
    content TEXT NOT NULL DEFAULT '',
    created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME
);
CREATE INDEX IF NOT EXISTS idx_chore_comments_chore_id ON chore_comments(chore_id);

CREATE TABLE IF NOT EXISTS favorites (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    user_id INTEGER NOT NULL,
    circle_id INTEGER NOT NULL DEFAULT 0,
    entity_type TEXT NOT NULL DEFAULT '',
    entity_id INTEGER NOT NULL DEFAULT 0,
    created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE (user_id, entity_type, entity_id)
);
CREATE INDEX IF NOT EXISTS idx_favorites_user_id ON favorites(user_id);

CREATE TABLE IF NOT EXISTS project_templates (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    circle_id INTEGER NOT NULL DEFAULT 0,
    created_by INTEGER NOT NULL DEFAULT 0,
    name TEXT NOT NULL DEFAULT '',
    description TEXT,
    data TEXT NOT NULL DEFAULT '{}',
    created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at DATETIME
);
CREATE INDEX IF NOT EXISTS idx_project_templates_circle_id ON project_templates(circle_id);

CREATE TABLE IF NOT EXISTS webhook_deliveries (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    circle_id INTEGER NOT NULL DEFAULT 0,
    event_type TEXT NOT NULL DEFAULT '',
    url TEXT NOT NULL DEFAULT '',
    payload TEXT NOT NULL DEFAULT '{}',
    signature TEXT NOT NULL DEFAULT '',
    status_code INTEGER,
    response_body TEXT,
    attempt INTEGER NOT NULL DEFAULT 1,
    success INTEGER NOT NULL DEFAULT 0,
    created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
);
CREATE INDEX IF NOT EXISTS idx_webhook_deliveries_circle ON webhook_deliveries(circle_id, id);

CREATE TABLE IF NOT EXISTS user_goals (
    user_id INTEGER PRIMARY KEY,
    daily_goal INTEGER NOT NULL DEFAULT 0,
    updated_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
);

CREATE TABLE IF NOT EXISTS recurrence_exceptions (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    chore_id INTEGER NOT NULL,
    circle_id INTEGER NOT NULL DEFAULT 0,
    occurrence_date DATETIME NOT NULL,
    action TEXT NOT NULL DEFAULT 'skip',
    new_date DATETIME,
    created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
    UNIQUE (chore_id, occurrence_date)
);
CREATE INDEX IF NOT EXISTS idx_recurrence_exceptions_chore ON recurrence_exceptions(chore_id);
