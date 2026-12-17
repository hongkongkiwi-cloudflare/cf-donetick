-- Data backfills for databases ported from the Go server (or created by an
-- earlier Worker build). Apply once after schema.sql / 001_todoist_features.sql:
--   wrangler d1 execute donetick --file=migrations/002_data_backfill.sql --remote

-- 1) Grant the full scope catalog to unrevoked API tokens that predate scopes.
--    Scope checks fail closed, so an empty scopes list rejects every request.
UPDATE api_tokens
SET scopes = '["chores:read","chores:write","chores:execute","chores:delete","chores:history:write","chores:approve","circle:read","profile:read","labels:read","labels:write","labels:delete","filters:read","filters:write","filters:delete","projects:read","projects:write","projects:delete","things:read","things:write","rewards:read","rewards:write","rewards:delete","rewards:redeem","rewards:approve"]'
WHERE revoked_at IS NULL
  AND (scopes IS NULL OR scopes = '' OR scopes = 'null' OR scopes = '[]');

-- 2) Give legacy rows with sync_version = 0 a unique, increasing version per
--    circle. Each stream gets a fixed offset so values never collide:
--    chores = base + id*4, histories = base + id*4 + 1, tombstones = base + id*4 + 2.
CREATE TEMP TABLE _sync_base AS
SELECT circle_id, MAX(v) AS base FROM (
    SELECT circle_id, sync_version AS v FROM chores WHERE circle_id != 0
    UNION ALL
    SELECT c.circle_id, h.sync_version FROM chore_histories h JOIN chores c ON c.id = h.chore_id
    UNION ALL
    SELECT circle_id, sync_version FROM tombstones WHERE circle_id != 0
) GROUP BY circle_id;

UPDATE chores
SET sync_version = (SELECT base FROM _sync_base b WHERE b.circle_id = chores.circle_id) + chores.id * 4
WHERE sync_version = 0
  AND EXISTS (SELECT 1 FROM _sync_base b WHERE b.circle_id = chores.circle_id);

UPDATE chore_histories
SET sync_version = (SELECT b.base FROM _sync_base b JOIN chores c ON c.circle_id = b.circle_id WHERE c.id = chore_histories.chore_id) + chore_histories.id * 4 + 1
WHERE sync_version = 0
  AND EXISTS (SELECT 1 FROM chores c JOIN _sync_base b ON b.circle_id = c.circle_id WHERE c.id = chore_histories.chore_id);

UPDATE tombstones
SET sync_version = (SELECT base FROM _sync_base b WHERE b.circle_id = tombstones.circle_id) + tombstones.id * 4 + 2
WHERE sync_version = 0
  AND EXISTS (SELECT 1 FROM _sync_base b WHERE b.circle_id = tombstones.circle_id);

DROP TABLE _sync_base;

-- 3) Move each circle's sync cursor up to the highest version in use.
INSERT INTO sync_cursors (circle_id, entity_type, max_version)
SELECT circle_id, 1, MAX(v) FROM (
    SELECT circle_id, sync_version AS v FROM chores WHERE circle_id != 0
    UNION ALL
    SELECT c.circle_id, h.sync_version FROM chore_histories h JOIN chores c ON c.id = h.chore_id
    UNION ALL
    SELECT circle_id, sync_version FROM tombstones WHERE circle_id != 0
) GROUP BY circle_id
ON CONFLICT (circle_id, entity_type)
DO UPDATE SET max_version = MAX(sync_cursors.max_version, excluded.max_version);
