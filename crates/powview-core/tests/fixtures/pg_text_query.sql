-- The comparison query. The session settings are pinned so the expected file
-- is independent of the server's defaults: tests/pg_text.rs runs
-- SET TIME ZONE 'UTC' and SET DateStyle = 'ISO, MDY' before this SELECT.
SELECT * FROM powview_text_types ORDER BY id;
