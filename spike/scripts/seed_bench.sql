-- Invoke DB Data-Path Spike: Dataset Uji 1.000.000 Baris
-- Jalankan dengan: psql "$DATABASE_URL" -f spike/scripts/seed_bench.sql

DROP TABLE IF EXISTS bench_1m;

CREATE TABLE bench_1m (
    id          BIGINT PRIMARY KEY,
    code        INTEGER,
    ratio       DOUBLE PRECISION,
    is_active   BOOLEAN,
    created_at  TIMESTAMPTZ,
    trace_id    UUID,
    title       TEXT,
    category    TEXT,
    amount      NUMERIC(14, 2),
    payload     JSONB,
    raw_blob    BYTEA,
    notes       TEXT
);

-- 1.000.000 baris campuran tipe data, ~15% NULL, plus payload JSON besar setiap 500 baris
INSERT INTO bench_1m (
    id, code, ratio, is_active, created_at, trace_id,
    title, category, amount, payload, raw_blob, notes
)
SELECT
    g AS id,
    CASE WHEN g % 7 = 0 THEN NULL ELSE (g % 100000)::INT END AS code,
    CASE WHEN g % 11 = 0 THEN NULL ELSE round(((g * 1.6180339887) % 1000.0)::NUMERIC, 4)::DOUBLE PRECISION END AS ratio,
    CASE WHEN g % 13 = 0 THEN NULL ELSE (g % 2 = 0) END AS is_active,
    CASE WHEN g % 17 = 0 THEN NULL ELSE TIMESTAMPTZ '2026-01-01 00:00:00+00' + (g || ' seconds')::INTERVAL END AS created_at,
    CASE WHEN g % 19 = 0 THEN NULL ELSE md5(g::TEXT)::UUID END AS trace_id,
    'Record #' || g || ' — Invoke DB Streaming Benchmark' AS title,
    (ARRAY['orders', 'invoices', 'ledger', 'inventory', 'audit', 'sessions', NULL])[1 + (g % 7)] AS category,
    CASE WHEN g % 9 = 0 THEN NULL ELSE ((g % 9999999) / 100.0)::NUMERIC(14, 2) END AS amount,
    CASE
        WHEN g % 500 = 0 THEN jsonb_build_object(
            'row', g,
            'kind', 'large_payload',
            'blob', repeat('{"k":"invoke-db-perf-check","v":1234567890},', 500)
        )
        WHEN g % 8 = 0 THEN NULL
        ELSE jsonb_build_object(
            'row', g,
            'status', CASE WHEN g % 3 = 0 THEN 'paid' ELSE 'pending' END,
            'tags', jsonb_build_array('pg', 'gpui', 'row_' || (g % 50))
        )
    END AS payload,
    CASE
        WHEN g % 10 = 0 THEN NULL
        WHEN g % 250 = 0 THEN decode(repeat('deadbeef', 1024), 'hex')
        ELSE decode(md5(g::TEXT), 'hex')
    END AS raw_blob,
    CASE
        WHEN g % 6 = 0 THEN NULL
        WHEN g % 25 = 0 THEN E'Baris pertama catatan\nBaris kedua dengan newline\nBaris ketiga'
        ELSE 'Catatan singkat baris ' || g
    END AS notes
FROM generate_series(1, 1000000) AS g;

ANALYZE bench_1m;
