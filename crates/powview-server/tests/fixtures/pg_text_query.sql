-- Spike B: the comparison query. The session settings are pinned so the
-- expected file is independent of the server's defaults; both clients run
-- these two SETs before this SELECT.
SELECT * FROM powview_spike_types ORDER BY id;
