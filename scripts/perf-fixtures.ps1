<#
.SYNOPSIS
  Fixtures for the PRD performance targets (v1 release gate), on the
  disposable containers from scripts\it-docker.ps1.

.DESCRIPTION
    scripts\perf-fixtures.ps1 up      # create the fixtures (idempotent)
    scripts\perf-fixtures.ps1 down     # drop them

  PostgreSQL  database perf10k:  10,000 tables in `public` (t_00001..t_10000,
              each with a PK and 2 columns) -> "list 10k tables < 500 ms".
              schema `big`: table big.rows with 1,000,000 rows -> TTFR / scroll.
  MySQL       database perf10k:  same 10,000 tables; big.rows 1,000,000 rows.

  Uses the real Windows clients (IDB_PSQL / IDB_MYSQL) from target\it-env.ps1.
  Connect from the app with the same host/port/user as invoke_it, database
  perf10k (the password is in target\it-env.ps1; it is never printed here).
#>
param([Parameter(Position = 0)][ValidateSet('up', 'down')][string]$Command = 'up')

$ErrorActionPreference = 'Stop'
$Root = Resolve-Path (Join-Path $PSScriptRoot '..')
$envFile = Join-Path $Root 'target\it-env.ps1'
if (-not (Test-Path -LiteralPath $envFile)) { throw "Run scripts\it-docker.ps1 up first ($envFile missing)" }
. $envFile

function Split-Url([string]$url) {
    $u = [Uri]$url
    $ui = $u.UserInfo.Split(':', 2)
    [pscustomobject]@{
        Host = $u.Host; Port = $u.Port; User = $ui[0]
        Password = [Uri]::UnescapeDataString($ui[1])
        Db = $u.AbsolutePath.TrimStart('/')
    }
}
$pg = Split-Url $env:DATABASE_URL
$my = Split-Url $env:MYSQL_URL

function Invoke-Psql([string]$db, [string]$sql) {
    $env:PGPASSWORD = $pg.Password
    try {
        & $env:IDB_PSQL -h $pg.Host -p $pg.Port -U $pg.User -d $db -v ON_ERROR_STOP=1 -q -X -c $sql
        if ($LASTEXITCODE -ne 0) { throw "psql failed ($sql)" }
    } finally { Remove-Item Env:PGPASSWORD -ErrorAction SilentlyContinue }
}

function Invoke-MysqlFile([string]$db, [string]$file) {
    $env:MYSQL_PWD = $my.Password
    try {
        # root is not needed: the test user owns invoke_it; creating a database needs it.
        Get-Content -LiteralPath $file -Raw | & $env:IDB_MYSQL -h $my.Host -P $my.Port -u $my.User --default-character-set=utf8mb4 $db
        if ($LASTEXITCODE -ne 0) { throw "mysql failed ($file)" }
    } finally { Remove-Item Env:MYSQL_PWD -ErrorAction SilentlyContinue }
}

if ($Command -eq 'down') {
    Invoke-Psql 'postgres' 'DROP DATABASE IF EXISTS perf10k WITH (FORCE)'
    # MySQL: dropping needs privileges the test user may lack; use the container.
    docker exec idb-it-mysql sh -c 'true' 2>$null | Out-Null
    Write-Host 'perf fixtures dropped (PostgreSQL); MySQL perf10k: DROP DATABASE perf10k as root if needed'
    return
}

# ---- PostgreSQL -------------------------------------------------------------
$exists = & {
    $env:PGPASSWORD = $pg.Password
    try { & $env:IDB_PSQL -h $pg.Host -p $pg.Port -U $pg.User -d postgres -X -t -A -c "SELECT 1 FROM pg_database WHERE datname='perf10k'" } finally { Remove-Item Env:PGPASSWORD -ErrorAction SilentlyContinue }
}
if ("$exists".Trim() -ne '1') { Invoke-Psql 'postgres' 'CREATE DATABASE perf10k' }
# Batches of 500 tables per transaction: 10,000 in one transaction would exceed
# max_locks_per_transaction.
for ($start = 1; $start -le 10000; $start += 500) {
    $end = [Math]::Min($start + 499, 10000)
    Invoke-Psql 'perf10k' "DO `$`$ BEGIN FOR i IN $start..$end LOOP EXECUTE format('CREATE TABLE IF NOT EXISTS public.t_%s (id integer PRIMARY KEY, name text, created_at timestamptz)', lpad(i::text, 5, '0')); END LOOP; END `$`$"
}
Invoke-Psql 'perf10k' 'CREATE SCHEMA IF NOT EXISTS big'
Invoke-Psql 'perf10k' "CREATE TABLE IF NOT EXISTS big.rows AS SELECT g AS id, md5(g::text) AS payload, (g % 1000) AS bucket, now() - (g || ' seconds')::interval AS ts, random() AS score FROM generate_series(1, 1000000) g"
Invoke-Psql 'perf10k' 'ANALYZE big.rows'
$n = & {
    $env:PGPASSWORD = $pg.Password
    try { & $env:IDB_PSQL -h $pg.Host -p $pg.Port -U $pg.User -d perf10k -X -t -A -c "SELECT (SELECT count(*) FROM information_schema.tables WHERE table_schema='public'), (SELECT count(*) FROM big.rows)" } finally { Remove-Item Env:PGPASSWORD -ErrorAction SilentlyContinue }
}
Write-Host "PostgreSQL perf10k ready: public tables | big.rows = $n"

# ---- MySQL (optional: needs CREATE on a new database) --------------------------
$tmp = Join-Path $env:TEMP "idb-perf-mysql-$([guid]::NewGuid().ToString('N')).sql"
try {
    $sb = New-Object System.Text.StringBuilder
    [void]$sb.AppendLine('CREATE DATABASE IF NOT EXISTS perf10k;')
    [void]$sb.AppendLine('USE perf10k;')
    for ($i = 1; $i -le 10000; $i++) {
        [void]$sb.AppendLine(('CREATE TABLE IF NOT EXISTS t_{0:D5} (id INT PRIMARY KEY, name VARCHAR(100), created_at DATETIME);' -f $i))
    }
    [void]$sb.AppendLine('CREATE TABLE IF NOT EXISTS big_rows (id INT PRIMARY KEY, payload CHAR(32), bucket INT, score DOUBLE);')
    [void]$sb.AppendLine('SET SESSION cte_max_recursion_depth = 1000000;')
    [void]$sb.AppendLine('INSERT IGNORE INTO big_rows WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM s WHERE n < 1000000) SELECT n, MD5(n), n % 1000, RAND() FROM s;')
    Set-Content -LiteralPath $tmp -Value $sb.ToString() -Encoding ASCII
    Invoke-MysqlFile '' $tmp
    Write-Host 'MySQL perf10k ready (10,000 tables + big_rows 1,000,000 rows)'
} catch {
    Write-Warning "MySQL fixtures skipped: $($_.Exception.Message) (the test user may lack CREATE DATABASE; grant it as root)"
} finally {
    Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
}
