//! Live PostgreSQL test (`DATABASE_URL`): grid cell text versus the server's own.
//!
//! The driver receives binary values. For every type here the cell must read
//! exactly like `value::text`, which is also what export and inline edit write.

use db_core::driver::{DbDriver, DbSession};

async fn cells(session: &mut Box<dyn DbSession>, sql: &str) -> Vec<String> {
    let result = session
        .execute_query(sql, 10)
        .await
        .unwrap_or_else(|e| panic!("{sql}: {e}"));
    let page = result.first_page.expect("one row").page;
    page.columns
        .iter()
        .map(|column| {
            let mut out = String::new();
            column.format_cell(0, 4096, &mut out);
            out
        })
        .collect()
}

/// Rendered like the server's text output.
const SAME_AS_SERVER: &[&str] = &[
    "'13:45:09.5'::time",
    "'00:00:00'::time",
    "'13:45:09+07'::timetz",
    "'01:02:03.25-03:30'::timetz",
    "'1 year 2 mons 3 days 04:05:06'::interval",
    "'-1 year -2 days +00:00:01'::interval",
    "'-1 days 02:03:00'::interval",
    "'0'::interval",
    "'100:00:00.000001'::interval",
    "'192.168.1.5/24'::inet",
    "'10.0.0.0/8'::cidr",
    "'08:00:2b:01:02:03'::macaddr",
    "'08:00:2b:01:02:03:04:05'::macaddr8",
    "array[1,2,3]::int[]",
    "array[]::int[]",
    "array[1,null,3]::int8[]",
    "array[[1,2],[3,4]]::int[]",
    "'[0:1]={7,8}'::int[]",
    "array['a','b c','d,e','f\"g','h\\i','','NULL',null]::text[]",
    "array[1.50,-0.001]::numeric[]",
    "array[true,false]",
    "array[1.5,1e20,1e-7,'NaN','-Infinity']::float8[]",
    "array[1.5,100,1e10]::float4[]",
    "array['2024-02-29','1999-12-31']::date[]",
    "array['13:00:00'::time]",
    "array['{\"a\":1}'::jsonb]",
    "array['192.168.0.1'::inet]",
    "array['(1,2),(0,0)'::box,'(3,3),(2,2)'::box]",
    "'[1,5)'::int4range",
    "'empty'::int4range",
    "'(,5)'::int8range",
    "'[1.5,2.5]'::numrange",
    "'[2024-01-01,2024-02-01)'::daterange",
    "'{[1,3),[5,7)}'::int4multirange",
    "'(1,2)'::point",
    "'[(0,0),(1,1)]'::lseg",
    "'(2,2),(0,0)'::box",
    "'{1,-1,0}'::line",
    "'<(0,0),2.5>'::circle",
    "'[(0,0),(1,1),(2,0)]'::path",
    "'((0,0),(1,1),(2,0))'::path",
    "'((0,0),(1,1),(2,0))'::polygon",
    "B'1010'::bit(4)",
    "B'101100111'::varbit",
    "'{\"a\":1}'::json",
    "'{\"a\": [1, 2]}'::jsonb",
    "'<a/>'::xml",
    "'a'::\"char\"",
    "'a:1A b:2 c'::tsvector",
    "'0/16B3748'::pg_lsn",
    "'42'::xid",
    "'42'::xid8",
    "'(3,7)'::tid",
    "row(1,'a b',null,array[1,2])::pg_temp.idb_pair",
    "'happy'::pg_temp.idb_mood",
    "array['sad','happy']::pg_temp.idb_mood[]",
    "5::pg_temp.idb_positive",
];

#[tokio::test]
async fn pg_cells_read_like_server_text() {
    let Some(url) = std::env::var("DATABASE_URL")
        .ok()
        .filter(|v| !v.trim().is_empty())
    else {
        eprintln!(
            "[integration::pg_types_it] skipping pg_cells_read_like_server_text: DATABASE_URL is not set"
        );
        return;
    };
    let (config, creds) = db_pg::connection_config_from_url(&url).expect("DATABASE_URL");
    let mut session = db_pg::PgDriver::new()
        .open_session(&config, &creds)
        .await
        .expect("session");
    // Temporary types vanish with the session.
    for sql in [
        "CREATE TYPE pg_temp.idb_pair AS (n int, s text, missing int, list int[])",
        "CREATE TYPE pg_temp.idb_mood AS ENUM ('happy', 'sad')",
        "CREATE DOMAIN pg_temp.idb_positive AS int CHECK (VALUE > 0)",
    ] {
        session.execute_query(sql, 10).await.expect(sql);
    }

    let mut wrong = Vec::new();
    for expression in SAME_AS_SERVER {
        let got = cells(
            &mut session,
            &format!("SELECT {expression} AS v, ({expression})::text AS t"),
        )
        .await;
        if got[0] != got[1] {
            wrong.push(format!(
                "{expression}: grid {:?}, server {:?}",
                got[0], got[1]
            ));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));

    // Host addresses print as `psql` shows them (`::text` would append /32).
    let got = cells(
        &mut session,
        "SELECT '172.18.0.4'::inet AS a, '2001:db8::1'::inet AS b",
    )
    .await;
    assert_eq!(got, ["172.18.0.4", "2001:db8::1"]);

    // Documented differences.
    let got = cells(
        &mut session,
        "SELECT '-12.34'::numeric::money AS m, 'pg_class'::regclass AS r",
    )
    .await;
    assert_eq!(got[0], "-12.34", "money without currency symbol");
    assert_eq!(got[1], "1259", "reg* types show the OID");

    // Whatever is shown can be written back (export and inline edit use it).
    for expression in [
        "'1 year 2 mons 3 days 04:05:06'::interval",
        "array['a','b c','f\"g','h\\i','',null]::text[]",
        "'[2024-01-01,2024-02-01)'::daterange",
        "array['2024-01-01 10:00:00+00'::timestamptz]",
    ] {
        let shown = cells(&mut session, &format!("SELECT {expression}")).await;
        let literal = shown[0].replace('\'', "''");
        let kind = cells(
            &mut session,
            &format!("SELECT pg_typeof({expression})::text"),
        )
        .await;
        let same = cells(
            &mut session,
            &format!("SELECT ('{literal}'::{}) = ({expression})", kind[0]),
        )
        .await;
        assert_eq!(same[0], "true", "{expression} shown as {:?}", shown[0]);
    }
}
