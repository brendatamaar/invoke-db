-- Invoke DB Data-Path Spike: Schema Uji 10.000 Tabel (target pg_catalog < 500 ms)
-- Menggunakan PROCEDURE + COMMIT per 500 tabel agar tidak menabrak default max_locks_per_transaction Postgres.
-- Jalankan dengan: psql "$DATABASE_URL" -f spike/scripts/seed_10k_tables.sql

DROP SCHEMA IF EXISTS bench_10k CASCADE;
CREATE SCHEMA bench_10k;

CREATE OR REPLACE PROCEDURE bench_10k._seed_tables()
LANGUAGE plpgsql
AS $$
DECLARE
    i INT;
BEGIN
    FOR i IN 1..10000 LOOP
        EXECUTE format(
            'CREATE TABLE bench_10k.tbl_%s (id BIGINT PRIMARY KEY, val TEXT)',
            lpad(i::TEXT, 5, '0')
        );
        IF i % 500 = 0 THEN
            COMMIT;
        END IF;
    END LOOP;
END;
$$;

CALL bench_10k._seed_tables();
DROP PROCEDURE bench_10k._seed_tables();

ANALYZE pg_catalog.pg_class;
ANALYZE pg_catalog.pg_namespace;
