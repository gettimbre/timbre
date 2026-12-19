-- Scope of the provider artwork referenced by `art_id`:
-- 0 = Public (safe to promote to shared library covers), 1 = Account,
-- NULL = legacy row stored before scope tracking (never promoted).
ALTER TABLE entities_item ADD COLUMN art_scope INTEGER;
