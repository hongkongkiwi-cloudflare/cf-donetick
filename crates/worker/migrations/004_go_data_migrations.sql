-- Data migrations ported from the old Go server migrations. Apply once to a
-- database that came from the Go server:
--   wrangler d1 execute donetick --file=migrations/004_go_data_migrations.sql --remote
-- The schema-level legacy column migrations (labels v1, meta v1, completed_at)
-- are not needed for databases created from schema.sql.

-- 1) Move telegram chat_id into user_notification_targets (type 1 = Telegram).
INSERT OR IGNORE INTO user_notification_targets (user_id, type, target_id, created_at)
SELECT id, 1, CAST(chat_id AS TEXT), CURRENT_TIMESTAMP
FROM users
WHERE chat_id IS NOT NULL AND chat_id != 0;

-- 2) Move notification_meta_v2 booleans into the templates array.
UPDATE chores
SET notification_meta_v2 = json_set(
    notification_meta_v2,
    '$.templates',
    json((
        SELECT json_group_array(json_object('value', v, 'unit', u))
        FROM (
            SELECT 0 AS v, 'm' AS u
            WHERE json_extract(chores.notification_meta_v2, '$.dueDate') = 1
            UNION ALL
            SELECT 1, 'd'
            WHERE json_extract(chores.notification_meta_v2, '$.nagging') = 1
            UNION ALL
            SELECT 2, 'd'
            WHERE json_extract(chores.notification_meta_v2, '$.nagging') = 1
            UNION ALL
            SELECT -3, 'h'
            WHERE json_extract(chores.notification_meta_v2, '$.predue') = 1
        )
    ))
)
WHERE notification_meta_v2 IS NOT NULL
  AND notification_meta_v2 != ''
  AND json_valid(notification_meta_v2)
  AND COALESCE(json_array_length(notification_meta_v2, '$.templates'), 0) = 0
  AND (
      json_extract(notification_meta_v2, '$.dueDate') = 1
      OR json_extract(notification_meta_v2, '$.nagging') = 1
      OR json_extract(notification_meta_v2, '$.predue') = 1
  );

-- 3) Rename legacy weekPattern value in frequency_meta_v2.
UPDATE chores
SET frequency_meta_v2 = json_set(frequency_meta_v2, '$.weekPattern', 'week_of_month')
WHERE frequency_meta_v2 IS NOT NULL
  AND frequency_meta_v2 != ''
  AND json_valid(frequency_meta_v2)
  AND json_extract(frequency_meta_v2, '$.weekPattern') = 'nth_day_of_month';

-- 4) Move chore history completed_at data: current schema already uses
--    performed_at, so only normalize rows that have no performed_at yet.
UPDATE chore_histories
SET performed_at = updated_at,
    status = CASE WHEN status = 0 THEN 1 ELSE status END
WHERE performed_at IS NULL;

-- 5) Mark existing chores private, matching the Go 2025-08-25 migration.
UPDATE chores
SET is_private = 1
WHERE is_private IS NULL OR is_private = 0;
