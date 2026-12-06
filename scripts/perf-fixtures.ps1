<#
.SYNOPSIS
  Fixtures for the PRD performance targets (v1 release gate), in their own containers.

.DESCRIPTION
    scripts\perf-fixtures.ps1 up      # start idb-perf-pg / idb-perf-mysql and create the fixtures (idempotent)
    scripts\perf-fixtures.ps1 down    # remove the containers, their volumes and target\perf-env.ps1

  Separate from scripts\it-docker.ps1 on purpose: those containers are memory-capped and keep
  their data in tmpfs, which cannot hold 10,000 tables plus a 1,000,000-row table.

  PostgreSQL  127.0.0.1:55433  database perf10k:
                10,000 tables in `public` (t_00001..t_10000, PK + 2 columns)  -> "list 10k tables < 500 ms"
                schema `big`: table big.rows, 1,000,000 rows                  -> first row / scroll
  MySQL       127.0.0.1:53307  database perf10k:
                10,000 tables (t_00001..t_10000) and big_rows with 1,000,000 rows.

  Credentials are generated per run and written to target\perf-env.ps1 (current user only);
  they are never printed. Needs Docker (or Kiri) and the Windows psql/mysql clients that
  scripts\it-docker.ps1 resolves into target\it-tools.
#>
param([Parameter(Position = 0)][ValidateSet('up', 'down')][string]$Command = 'up')

$ErrorActionPreference = 'Stop'
$Root = Resolve-Path (Join-Path $PSScriptRoot '..')
$EnvFile = Join-Path $Root 'target\perf-env.ps1'
$PgPort = 55433
$MyPort = 53307
$PgImage = 'postgres:17-alpine'
$MyImage = 'mysql:8.4'

# Run a native command with stderr discarded (Windows PowerShell 5.1 turns native stderr into
# a terminating error under $ErrorActionPreference = 'Stop').
function Invoke-Quiet([scriptblock]$Block) {
    $old = $ErrorActionPreference; $ErrorActionPreference = 'Continue'
    try { return (& $Block 2>$null) } finally { $ErrorActionPreference = $old }
}

function Get-RandomSecret {
    $bytes = New-Object byte[] 32
    [System.Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
    ([Convert]::ToBase64String($bytes) -replace '[^A-Za-z0-9]', '').Substring(0, 20)
}

function Find-ClientTool([string]$Exe) {
    $hit = Get-ChildItem (Join-Path $Root 'target\it-tools') -Recurse -Filter $Exe -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($hit) { return $hit.FullName }
    $cmd = Get-Command $Exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    throw "$Exe not found (run scripts\it-docker.ps1 up once to unpack the clients into target\it-tools)"
}

if ($Command -eq 'down') {
    Invoke-Quiet { & docker rm -f idb-perf-pg idb-perf-mysql } | Out-Null
    Invoke-Quiet { & docker volume rm idb-perf-pg-data idb-perf-mysql-data } | Out-Null
    $global:LASTEXITCODE = 0
    if (Test-Path -LiteralPath $EnvFile) { Remove-Item -LiteralPath $EnvFile -Force }
    Write-Host 'perf containers, volumes and target\perf-env.ps1 removed'
    return
}

if (-not (Get-Command docker -ErrorAction SilentlyContinue)) { throw 'docker not found on PATH' }
Invoke-Quiet { & docker info } | Out-Null
if ($LASTEXITCODE -ne 0) { throw 'container engine is not running' }
$psql = Find-ClientTool 'psql.exe'
$mysql = Find-ClientTool 'mysql.exe'

function Test-Running([string]$Name) {
    $s = Invoke-Quiet { & docker inspect -f '{{.State.Running}}' $Name }
    return ($LASTEXITCODE -eq 0 -and "$s".Trim() -eq 'true')
}

if (-not ((Test-Path -LiteralPath $EnvFile) -and (Test-Running idb-perf-pg) -and (Test-Running idb-perf-mysql))) {
    Invoke-Quiet { & docker rm -f idb-perf-pg idb-perf-mysql } | Out-Null
    Invoke-Quiet { & docker volume rm idb-perf-pg-data idb-perf-mysql-data } | Out-Null
    $global:LASTEXITCODE = 0
    $pgPw = Get-RandomSecret; $myPw = Get-RandomSecret; $myRoot = Get-RandomSecret

    & docker run -d --name idb-perf-pg -e POSTGRES_USER=invoke "-e" "POSTGRES_PASSWORD=$pgPw" -e POSTGRES_DB=perf10k `
        -p "127.0.0.1:${PgPort}:5432" -v idb-perf-pg-data:/var/lib/postgresql/data $PgImage `
        -c fsync=off -c synchronous_commit=off -c shared_buffers=256MB | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'docker run postgres failed' }
    & docker run -d --name idb-perf-mysql "-e" "MYSQL_ROOT_PASSWORD=$myRoot" -e MYSQL_DATABASE=perf10k -e MYSQL_USER=invoke "-e" "MYSQL_PASSWORD=$myPw" `
        -p "127.0.0.1:${MyPort}:3306" -v idb-perf-mysql-data:/var/lib/mysql $MyImage `
        --skip-name-resolve --innodb-flush-log-at-trx-commit=0 --innodb-buffer-pool-size=512M --table-open-cache=12000 | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'docker run mysql failed' }

    $lines = @(
        "`$env:PERF_PG_URL='postgres://invoke:$pgPw@127.0.0.1:$PgPort/perf10k'",
        "`$env:PERF_MYSQL_URL='mysql://invoke:$myPw@127.0.0.1:$MyPort/perf10k'",
        "`$env:PERF_PSQL='$psql'",
        "`$env:PERF_MYSQL='$mysql'"
    )
    Set-Content -LiteralPath $EnvFile -Value $lines -Encoding ASCII
    Invoke-Quiet { & icacls $EnvFile /inheritance:r /grant:r "${env:USERNAME}:(R,W)" } | Out-Null
    $global:LASTEXITCODE = 0
}
. $EnvFile

function Split-Url([string]$url) {
    $u = [Uri]$url; $ui = $u.UserInfo.Split(':', 2)
    [pscustomobject]@{ Host = $u.Host; Port = $u.Port; User = $ui[0]; Password = [Uri]::UnescapeDataString($ui[1]); Db = $u.AbsolutePath.TrimStart('/') }
}
$pg = Split-Url $env:PERF_PG_URL
$my = Split-Url $env:PERF_MYSQL_URL

function Wait-For([string]$What, [scriptblock]$Probe) {
    for ($i = 0; $i -lt 90; $i++) {
        $ok = $false
        try { $ok = [bool](& $Probe) } catch { $ok = $false }
        if ($ok) { Write-Host "  $What ready"; return }
        Start-Sleep -Seconds 2
    }
    throw "$What did not become ready"
}

function Invoke-Psql([string]$sql) {
    $env:PGPASSWORD = $pg.Password
    try {
        & $psql -h $pg.Host -p $pg.Port -U $pg.User -d $pg.Db -v ON_ERROR_STOP=1 -q -X -c $sql
        if ($LASTEXITCODE -ne 0) { throw 'psql failed' }
    } finally { Remove-Item Env:PGPASSWORD -ErrorAction SilentlyContinue }
}
function Get-PsqlValue([string]$sql) {
    $env:PGPASSWORD = $pg.Password
    try { return "$(& $psql -h $pg.Host -p $pg.Port -U $pg.User -d $pg.Db -X -t -A -c $sql)".Trim() } finally { Remove-Item Env:PGPASSWORD -ErrorAction SilentlyContinue }
}
function Get-MysqlValue([string]$sql) {
    $env:MYSQL_PWD = $my.Password
    try { return "$(& $mysql -h $my.Host -P $my.Port -u $my.User -N -B -e $sql $my.Db)".Trim() } finally { Remove-Item Env:MYSQL_PWD -ErrorAction SilentlyContinue }
}

Wait-For 'postgres' { (Get-PsqlValue 'SELECT 1') -eq '1' }
Wait-For 'mysql' { (Get-MysqlValue 'SELECT 1') -eq '1' }

# ---- PostgreSQL ------------------------------------------------------------------------
# 500 tables per transaction: 10,000 in one would exceed max_locks_per_transaction.
if ((Get-PsqlValue "SELECT count(*) FROM information_schema.tables WHERE table_schema='public'") -ne '10000') {
    for ($start = 1; $start -le 10000; $start += 500) {
        $end = [Math]::Min($start + 499, 10000)
        Invoke-Psql "DO `$`$ BEGIN FOR i IN $start..$end LOOP EXECUTE format('CREATE TABLE IF NOT EXISTS public.t_%s (id integer PRIMARY KEY, name text, created_at timestamptz)', lpad(i::text, 5, '0')); END LOOP; END `$`$"
    }
}
Invoke-Psql 'CREATE SCHEMA IF NOT EXISTS big'
Invoke-Psql "CREATE TABLE IF NOT EXISTS big.rows AS SELECT g AS id, md5(g::text) AS payload, (g % 1000) AS bucket, now() - (g || ' seconds')::interval AS ts, random() AS score FROM generate_series(1, 1000000) g"
Invoke-Psql 'ANALYZE big.rows'
Write-Host ("PostgreSQL perf10k ready: public tables = {0}, big.rows = {1}" -f (Get-PsqlValue "SELECT count(*) FROM information_schema.tables WHERE table_schema='public'"), (Get-PsqlValue 'SELECT count(*) FROM big.rows'))

# ---- MySQL -----------------------------------------------------------------------------
$tables = [int](Get-MysqlValue "SELECT count(*) FROM information_schema.tables WHERE table_schema='perf10k' AND table_name LIKE 't\_%'")
$tmp = Join-Path $env:TEMP "idb-perf-mysql-$([guid]::NewGuid().ToString('N')).sql"
try {
    $sb = New-Object System.Text.StringBuilder
    for ($i = 1; $i -le 10000; $i++) {
        [void]$sb.AppendLine(('CREATE TABLE IF NOT EXISTS t_{0:D5} (id INT PRIMARY KEY, name VARCHAR(100), created_at DATETIME);' -f $i))
    }
    [void]$sb.AppendLine('CREATE TABLE IF NOT EXISTS big_rows (id INT PRIMARY KEY, payload CHAR(32), bucket INT, score DOUBLE);')
    [void]$sb.AppendLine('SET SESSION cte_max_recursion_depth = 1000000;')
    [void]$sb.AppendLine('INSERT IGNORE INTO big_rows WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM s WHERE n < 1000000) SELECT n, MD5(n), n % 1000, RAND() FROM s;')
    Set-Content -LiteralPath $tmp -Value $sb.ToString() -Encoding ASCII
    if ($tables -lt 10000) {
        $env:MYSQL_PWD = $my.Password
        try {
            Get-Content -LiteralPath $tmp -Raw | & $mysql -h $my.Host -P $my.Port -u $my.User --default-character-set=utf8mb4 $my.Db
            if ($LASTEXITCODE -ne 0) { throw 'mysql failed' }
        } finally { Remove-Item Env:MYSQL_PWD -ErrorAction SilentlyContinue }
    }
} finally {
    Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue
}
Write-Host ("MySQL perf10k ready: tables = {0}, big_rows = {1}" -f (Get-MysqlValue "SELECT count(*) FROM information_schema.tables WHERE table_schema='perf10k' AND table_name LIKE 't\_%'"), (Get-MysqlValue 'SELECT count(*) FROM big_rows'))
Write-Host "env file: $EnvFile  (PERF_PG_URL, PERF_MYSQL_URL; dot-source it)"
