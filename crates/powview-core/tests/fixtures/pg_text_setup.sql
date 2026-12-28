-- Fixture of tests/pg_text.rs: every value below is deterministic, so the rows
-- decoded by pow/view can be compared byte for byte with the known output in
-- pg_text_expected.json.
--
-- Custom enum, domain and composite types live in pg_temp on purpose: they
-- exercise non-built-in type OIDs without depending on a schema outside this
-- script, and they vanish with the session.
DROP TABLE IF EXISTS pg_temp.powview_text_types;
DROP TYPE IF EXISTS pg_temp.fixture_address;
DROP TYPE IF EXISTS pg_temp.fixture_email;
DROP TYPE IF EXISTS pg_temp.fixture_mood;

CREATE TYPE pg_temp.fixture_mood AS ENUM ('happy', 'neutral', 'sad', 'very long enum label with spaces');
CREATE DOMAIN pg_temp.fixture_email AS text CHECK (VALUE ~ '^[^@]+@[^@]+$');
CREATE TYPE pg_temp.fixture_address AS (street text, city text, zip text);

CREATE TEMP TABLE powview_text_types (
  id            integer PRIMARY KEY,
  label         text NOT NULL,
  small         smallint,
  regular       integer,
  big           bigint,
  exact         numeric(12, 4),
  unbounded     numeric,
  approx        real,
  dbl           double precision,
  price         money,
  flag          boolean,
  flag_required boolean NOT NULL,
  short_code    varchar(8),
  fixed         char(3),
  note          text,
  contact       pg_temp.fixture_email,
  ident         uuid,
  day           date,
  clock         time,
  clock_tz      timetz,
  moment        timestamp,
  moment_tz     timestamptz,
  duration      interval,
  doc           json,
  docb          jsonb,
  xml_doc       xml,
  search        tsvector,
  ip            inet,
  net           cidr,
  mac           macaddr,
  bytes         bytea,
  bits          bit(8),
  varbits       varbit(16),
  ints          integer[],
  texts         text[],
  uuids         uuid[],
  dates         date[],
  matrix        integer[][],
  moods         pg_temp.fixture_mood[],
  mood          pg_temp.fixture_mood,
  rating        smallint CHECK (rating BETWEEN 1 AND 5),
  address       pg_temp.fixture_address,
  location      point,
  span          int4range,
  period        tstzrange
);

INSERT INTO powview_text_types (
  id, label, small, regular, big, exact, unbounded, approx, dbl, price,
  flag, flag_required, short_code, fixed, note, contact, ident,
  day, clock, clock_tz, moment, moment_tz, duration,
  doc, docb, xml_doc, search, ip, net, mac, bytes, bits, varbits,
  ints, texts, uuids, dates, matrix, moods, mood, rating, address, location, span, period
) VALUES
  (1, 'edge minimums',
   -32768, -2147483648, -9223372036854775808,
   -99999999.9999, -1e-30, -3.4e38, -1.7976931348623157e308, -92233720368547758.08,
   false, false, '', 'a', '', 'a@b.co', '00000000-0000-4000-8000-000000000001',
   '4713-01-01 BC', '00:00', '00:00+14', '4713-01-01 00:00 BC', '-infinity', '-178000000 years',
   '[]', '{}', '<empty/>', '', '0.0.0.0', '0.0.0.0/0', '00:00:00:00:00:00', '\x', B'00000000', B'',
   '{}', '{}', '{}', '{}', '{}', '{}', 'happy', 1,
   ROW('', '', '')::pg_temp.fixture_address, '(0,0)', 'empty', 'empty'),

  (2, 'edge maximums',
   32767, 2147483647, 9223372036854775807,
   99999999.9999, 1e100, 'NaN', 'Infinity', 92233720368547758.07,
   true, true, 'ZZZZZZZZ', 'zzz', repeat('z', 200), 'very.long.name+tag@sub.example.org',
   'ffffffff-ffff-4fff-8fff-ffffffffffff',
   '5874897-12-31', '24:00', '23:59:59.999999-12', '294276-12-31 23:59:59', 'infinity', '178000000 years',
   '{"deep":{"deeper":{"deepest":{"bottom":[1,[2,[3,[4]]]]}}}}',
   jsonb_build_object('n', 1e20, 'big', repeat('x', 20)),
   '<root><child attr="1">text</child></root>',
   to_tsvector('english', 'The quick brown fox jumps over the lazy dog'),
   '255.255.255.255', '255.255.255.255/32', 'ff:ff:ff:ff:ff:ff', decode(repeat('ff', 8), 'hex'),
   B'11111111', B'1111111111111111',
   ARRAY[2147483647, -2147483648],
   ARRAY['a', 'b,c', '"quoted"', E'back\\slash', 'curly {brace}', 'NULL', '', NULL],
   ARRAY['00000000-0000-4000-8000-000000000001', 'ffffffff-ffff-4fff-8fff-ffffffffffff']::uuid[],
   ARRAY['2000-01-01', 'infinity']::date[],
   '{{1,2,3},{4,5,6},{7,8,9}}',
   ARRAY['happy', 'neutral', 'sad', 'very long enum label with spaces']::pg_temp.fixture_mood[],
   'very long enum label with spaces', 5,
   ROW('Jl. Jenderal Sudirman Kav. 52-53', 'Jakarta Selatan', '12190')::pg_temp.fixture_address,
   '(106.8229,-6.2297)', '[1,1000000)', tstzrange('2020-01-01 00:00:00+00', '2020-01-02 00:00:00+00', '[)')),

  (3, 'all NULL', NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
   NULL, false, NULL, NULL, NULL, NULL, NULL,
   NULL, NULL, NULL, NULL, NULL, NULL,
   NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
   NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL),

  (4, 'unicode & emoji',
   1, 1, 1, 1, 1, 1, 1, 1,
   true, false, 'ñ✓', 'ÄÖÜ', 'Halo dunia 👋 / こんにちは世界 / مرحبا بالعالم / Привет, мир / 🇮🇩🚀🔥',
   'josé@exämple.com', '123e4567-e89b-42d3-a456-426614174000',
   '2024-02-29', '12:34:56', '12:34:56+07', '2024-02-29 12:34:56.123456', '2024-02-29 12:34:56+07', '1 day 02:03:04',
   E'{"emoji":"🎉","rtl":"שלום","escaped":"line\\nbreak \\"quoted\\" \\\\ backslash"}',
   '{"日本語":"キー","emoji":["🍕","🍔"]}',
   '<p lang="ja">日本語</p>',
   to_tsvector('simple', 'naïve café résumé'),
   '2001:db8::1', '2001:db8::/32', '08:00:2b:01:02:03', convert_to('héllo wörld', 'UTF8'),
   B'10101010', B'101',
   '{1,2,3}',
   ARRAY['emoji 🎉', 'comma, inside', 'quote " inside', E'back\\slash', 'curly {braces}', '', NULL],
   NULL, NULL, NULL, '{neutral}', 'neutral', 3,
   ROW('Jalan "Kenangan", No. 7', 'Yogyakarta', NULL)::pg_temp.fixture_address,
   '(-0.5,0.25)', '[-10,10]', tstzrange('2020-01-01 00:00:00+00', '2020-01-02 00:00:00+00', '[)')),

  (5, 'special numbers',
   0, 0, 0, 0, 'NaN', 'NaN', 'Infinity', 0,
   NULL, true, '0', '000', E'first line\nsecond line\twith tab\r\nwindows line ending', NULL,
   '00000000-0000-0000-0000-000000000000',
   'epoch', 'allballs', NULL, 'epoch', 'epoch', '-1 day +02:00',
   '0', '0', NULL, NULL, '127.0.0.1', '127.0.0.0/8', NULL, NULL, NULL, NULL,
   '{0}', '{"0"}', '{00000000-0000-0000-0000-000000000000}', '{epoch}', NULL, NULL,
   NULL, NULL, NULL, '(NaN,Infinity)', '[0,0]', NULL),

  (6, 'looks like other types',
   42, 42, 42, 42, 42, 42, 42, 42,
   true, true, 'NULL', 'nul', 'NULL', 'null@null.io', '00000000-0000-4000-8000-00000000000a',
   '1999-12-31', '23:59', '23:59-05', '1999-12-31 23:59:59', '1999-12-31 23:59:59-05', 'P1Y2M3DT4H5M6S',
   '"just a string"', '"null"', NULL, NULL, '192.168.1.1', '192.168.1.0/24', NULL, convert_to('NULL', 'UTF8'), NULL, NULL,
   NULL, ARRAY['NULL', 'null', 'true', '{}'], NULL, NULL, NULL, NULL,
   NULL, NULL, NULL, NULL, NULL, NULL);
