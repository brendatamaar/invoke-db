<#
.SYNOPSIS
  Disposable Postgres 16 + MySQL 8.4 + OpenSSH for the live integration tests
  on Windows (Docker Desktop). Counterpart of scripts/it-docker.sh.

.DESCRIPTION
    scripts\it-docker.ps1 up      # start (idempotent), writes target\it-env.ps1
    scripts\it-docker.ps1 test    # up + run the live suite, fail on any skip
    scripts\it-docker.ps1 down    # remove containers + network (images kept)

  Safety:
    * every container is named idb-it-* and nothing else is touched;
    * all three share the user-defined network idb-it-net;
    * ports are published on 127.0.0.1 only; passwords are random per `up`
      and only ever written to target\it-env.ps1 (gitignored, never printed);
    * sshd cannot use --network host on Docker Desktop. Instead the sshd
      container runs socat so ITS OWN 127.0.0.1:<pg>/<mysql> reach the DB
      containers. DATABASE_URL / MYSQL_URL / PermitOpen are then identical to
      the Linux harness and the tests need no changes.

  The DB client tools (IDB_PG_DUMP ...) are REAL Windows binaries, not shims.
  Lookup order per tool family: $env:IDB_IT_PG_BIN / $env:IDB_IT_MYSQL_BIN,
  target\it-tools\*\bin, Program Files\PostgreSQL|MySQL, PATH.
#>
param(
    [Parameter(Position = 0)]
    [ValidateSet('up', 'down', 'test')]
    [string]$Command = ''
)

$ErrorActionPreference = 'Stop'
$Root = Resolve-Path (Join-Path $PSScriptRoot '..')
$EnvFile = Join-Path $Root 'target\it-env.ps1'
$Network = 'idb-it-net'
$PgPort = if ($env:IDB_IT_PG_PORT) { $env:IDB_IT_PG_PORT } else { '55432' }
$MyPort = if ($env:IDB_IT_MYSQL_PORT) { $env:IDB_IT_MYSQL_PORT } else { '53306' }
$SshPort = if ($env:IDB_IT_SSH_PORT) { $env:IDB_IT_SSH_PORT } else { '52222' }
$PgImage = 'postgres:17-alpine'   # must be >= the Windows pg_dump major (17.x): older servers reject SET transaction_timeout
$MyImage = 'mysql:8.4'
$SshImage = 'idb-it-sshd:local'

function Get-RandomSecret {
    $bytes = New-Object byte[] 32
    [System.Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
    $chars = [Convert]::ToBase64String($bytes) -replace '[^A-Za-z0-9]', ''
    return $chars.Substring(0, 20)
}

# Run docker; throw on non-zero exit. Output is returned (or discarded by caller).
function Invoke-Docker {
    $out = & docker @args
    if ($LASTEXITCODE -ne 0) { throw "docker $($args[0]) failed (exit $LASTEXITCODE; arguments not echoed, they may hold secrets)" }
    return $out
}

# Run a native command with stderr discarded. Windows PowerShell 5.1 turns native stderr into a
# terminating error under $ErrorActionPreference=Stop (e.g. "network not found"), so relax it here.
function Invoke-Quiet([scriptblock]$Block) {
    $old = $ErrorActionPreference; $ErrorActionPreference = 'Continue'
    try { return (& $Block 2>$null) } finally { $ErrorActionPreference = $old }
}

function Test-ContainerRunning([string]$Name) {
    $state = Invoke-Quiet { & docker inspect -f '{{.State.Running}}' $Name }
    return ($LASTEXITCODE -eq 0 -and "$state".Trim() -eq 'true')
}

function Wait-For([string]$What, [scriptblock]$Probe) {
    for ($i = 0; $i -lt 90; $i++) {
        $ok = $false
        try { $ok = [bool](& $Probe) } catch { $ok = $false }
        if ($ok) { Write-Host "  $What ready"; return }
        Start-Sleep -Seconds 2
    }
    throw "$What did not become ready"
}

function Test-Tcp([string]$HostName, [int]$Port) {
    $c = New-Object System.Net.Sockets.TcpClient
    try {
        $iar = $c.BeginConnect($HostName, $Port, $null, $null)
        if (-not $iar.AsyncWaitHandle.WaitOne(1000)) { return $false }
        $c.EndConnect($iar)
        return $true
    } catch { return $false } finally { $c.Close() }
}

function Find-Tool([string]$Exe, [string[]]$Dirs) {
    foreach ($d in $Dirs) {
        if ($d -and (Test-Path -LiteralPath (Join-Path $d $Exe))) { return (Join-Path $d $Exe) }
    }
    $cmd = Get-Command $Exe -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    return $null
}

function Resolve-ClientTools {
    $pgDirs = @($env:IDB_IT_PG_BIN)
    $pgDirs += @(Get-ChildItem (Join-Path $Root 'target\it-tools') -Directory -ErrorAction SilentlyContinue |
            ForEach-Object { Join-Path $_.FullName 'bin'; Join-Path $_.FullName 'pgsql\bin' })
    $pgDirs += @(Get-ChildItem "$env:ProgramFiles\PostgreSQL" -Directory -ErrorAction SilentlyContinue |
            Sort-Object Name -Descending | ForEach-Object { Join-Path $_.FullName 'bin' })
    $myDirs = @($env:IDB_IT_MYSQL_BIN)
    $myDirs += @(Get-ChildItem (Join-Path $Root 'target\it-tools') -Directory -ErrorAction SilentlyContinue |
            ForEach-Object { Join-Path $_.FullName 'bin' })
    $myDirs += @(Get-ChildItem "$env:ProgramFiles\MySQL" -Directory -ErrorAction SilentlyContinue |
            Sort-Object Name -Descending | ForEach-Object { Join-Path $_.FullName 'bin' })

    $tools = [ordered]@{
        IDB_PG_DUMP    = Find-Tool 'pg_dump.exe' $pgDirs
        IDB_PG_RESTORE = Find-Tool 'pg_restore.exe' $pgDirs
        IDB_PSQL       = Find-Tool 'psql.exe' $pgDirs
        IDB_MYSQLDUMP  = Find-Tool 'mysqldump.exe' $myDirs
        IDB_MYSQL      = Find-Tool 'mysql.exe' $myDirs
    }
    $missing = @($tools.Keys | Where-Object { -not $tools[$_] })
    if ($missing.Count -gt 0) {
        throw "Windows client tools not found for: $($missing -join ', '). Install the PostgreSQL / MySQL client binaries or set IDB_IT_PG_BIN / IDB_IT_MYSQL_BIN."
    }
    return $tools
}

function Remove-Containers {
    Invoke-Quiet { & docker rm -f idb-it-pg idb-it-mysql idb-it-sshd } | Out-Null
    $global:LASTEXITCODE = 0
}

function Invoke-Down {
    Remove-Containers
    Invoke-Quiet { & docker network rm $Network } | Out-Null
    $global:LASTEXITCODE = 0
    if (Test-Path -LiteralPath $EnvFile) { Remove-Item -LiteralPath $EnvFile -Force }
    Write-Host 'idb-it containers removed'
}

function Invoke-Up {
    New-Item -ItemType Directory -Force -Path (Join-Path $Root 'target') | Out-Null
    if (-not (Get-Command docker -ErrorAction SilentlyContinue)) { throw 'docker not found on PATH' }
    Invoke-Quiet { & docker info } | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'Docker daemon is not running (start Docker Desktop)' }

    if ((Test-Path -LiteralPath $EnvFile) -and (Test-ContainerRunning idb-it-pg) -and
        (Test-ContainerRunning idb-it-mysql) -and (Test-ContainerRunning idb-it-sshd)) {
        Write-Host "idb-it containers already running ($EnvFile)"
        return
    }
    Invoke-Down | Out-Null

    $tools = Resolve-ClientTools   # fail early, before starting anything
    $pgPw = Get-RandomSecret; $myPw = Get-RandomSecret
    $myRootPw = Get-RandomSecret; $sshPw = Get-RandomSecret

    Invoke-Docker network create $Network | Out-Null

    Write-Host "Building $SshImage ..."
    Invoke-Quiet { & docker build -q -t $SshImage (Join-Path $Root 'scripts\it-sshd') } | Out-Null
    if ($LASTEXITCODE -ne 0) {
        # Offline / registry unreachable: an image built earlier is still usable.
        Invoke-Quiet { & docker image inspect $SshImage } | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "building $SshImage failed and no earlier image exists" }
        Write-Warning "building $SshImage failed; reusing the existing image (changes in scripts\it-sshd are NOT applied)"
    }

    Write-Host "Starting idb-it-pg ($PgImage) on 127.0.0.1:$PgPort"
    Invoke-Docker run -d --name idb-it-pg --network $Network --memory 256m --cpus 1 `
        -e POSTGRES_USER=invoke -e "POSTGRES_PASSWORD=$pgPw" -e POSTGRES_DB=invoke_it `
        -p "127.0.0.1:${PgPort}:5432" --tmpfs "/var/lib/postgresql/data:rw,size=512m" `
        $PgImage -c fsync=off -c shared_buffers=32MB | Out-Null

    Write-Host "Starting idb-it-mysql ($MyImage) on 127.0.0.1:$MyPort"
    # performance_schema stays ON: the Phase 7 monitor reads data_lock_waits.
    Invoke-Docker run -d --name idb-it-mysql --network $Network --memory 768m --cpus 1 `
        -e "MYSQL_ROOT_PASSWORD=$myRootPw" -e MYSQL_DATABASE=invoke_it `
        -e MYSQL_USER=invoke -e "MYSQL_PASSWORD=$myPw" `
        -p "127.0.0.1:${MyPort}:3306" --tmpfs "/var/lib/mysql:rw,size=1g" `
        $MyImage --innodb-buffer-pool-size=64M --skip-name-resolve `
        --innodb-lock-wait-timeout=30 | Out-Null

    Write-Host "Starting idb-it-sshd on 127.0.0.1:$SshPort (forwarding limited to the test DBs)"
    $sshLog = if ($env:IDB_IT_SSHD_LOG_LEVEL) { $env:IDB_IT_SSHD_LOG_LEVEL } else { 'DEBUG1' }
    Invoke-Docker run -d --name idb-it-sshd --network $Network --memory 64m `
        -p "127.0.0.1:${SshPort}:${SshPort}" `
        -e "SSH_TEST_PASSWORD=$sshPw" -e "SSHD_PORT=$SshPort" -e SSHD_LISTEN=0.0.0.0 `
        -e "SSHD_PERMIT_OPEN=127.0.0.1:$PgPort 127.0.0.1:$MyPort" `
        -e "SOCAT_FORWARDS=127.0.0.1:$PgPort=idb-it-pg:5432 127.0.0.1:$MyPort=idb-it-mysql:3306" `
        -e "SSHD_LOG_LEVEL=$sshLog" `
        $SshImage | Out-Null

    Wait-For 'postgres' { Invoke-Quiet { & docker exec idb-it-pg pg_isready -U invoke -d invoke_it -h 127.0.0.1 } | Out-Null; $LASTEXITCODE -eq 0 }
    Wait-For 'mysql' { Invoke-Quiet { & docker exec -e "MYSQL_PWD=$myPw" idb-it-mysql mysql -uinvoke -h 127.0.0.1 -e 'SELECT 1' invoke_it } | Out-Null; $LASTEXITCODE -eq 0 }
    # DBA-style grants for the monitor: see every session + lock waits.
    Invoke-Quiet { & docker exec -e "MYSQL_PWD=$myRootPw" idb-it-mysql mysql -uroot -h 127.0.0.1 -e `
        "GRANT PROCESS ON *.* TO 'invoke'@'%'; GRANT SELECT ON performance_schema.* TO 'invoke'@'%';" } | Out-Null
    $global:LASTEXITCODE = 0
    Wait-For 'sshd' { Test-Tcp '127.0.0.1' ([int]$SshPort) }
    # socat inside sshd must reach both DBs (checks the whole forward chain).
    Wait-For 'sshd -> postgres/mysql forwards' {
        Invoke-Quiet { & docker exec idb-it-sshd sh -c "nc -z 127.0.0.1 $PgPort && nc -z 127.0.0.1 $MyPort" } | Out-Null
        $LASTEXITCODE -eq 0
    }

    $lines = @(
        "`$env:DATABASE_URL='postgres://invoke:$pgPw@127.0.0.1:$PgPort/invoke_it'",
        "`$env:MYSQL_URL='mysql://invoke:$myPw@127.0.0.1:$MyPort/invoke_it'",
        "`$env:SSH_TEST_HOST='127.0.0.1'",
        "`$env:SSH_TEST_PORT='$SshPort'",
        "`$env:SSH_TEST_USER='tunnel'",
        "`$env:SSH_TEST_PASSWORD='$sshPw'"
    )
    foreach ($k in $tools.Keys) { $lines += "`$env:$k='$($tools[$k])'" }
    # ASCII, no BOM issues for dot-sourcing.
    Set-Content -LiteralPath $EnvFile -Value $lines -Encoding ASCII
    # Restrict to the current user (secrets inside).
    Invoke-Quiet { & icacls $EnvFile /inheritance:r /grant:r "${env:USERNAME}:(R,W)" } | Out-Null
    $global:LASTEXITCODE = 0
    Write-Host "Wrote $EnvFile  (dot-source it, then: cargo test -p integration)"
}

function Invoke-Tests {
    Invoke-Up
    . $EnvFile
    Set-Location $Root
    $log = Join-Path $Root 'target\it-test.log'
    # cmd /c so cargo's stderr is not wrapped into ErrorRecords by PS 5.1.
    cmd /c "cargo test --workspace --no-fail-fast -- --test-threads=1 --nocapture 2>&1" |
        Tee-Object -FilePath $log
    $code = $LASTEXITCODE
    $skips = @(Select-String -Path $log -Pattern '\[integration::[a-z_]+\] skipping').Count
    Write-Host ''
    Write-Host "cargo test exit=$code, skip lines=$skips (log: $log)"
    if ($code -ne 0) { exit $code }
    if ($skips -gt 0) { Write-Error "$skips test(s) skipped silently - the gate requires 0"; exit 3 }
}

switch ($Command) {
    'up' { Invoke-Up }
    'down' { Invoke-Down }
    'test' { Invoke-Tests }
    default { Write-Host 'usage: scripts\it-docker.ps1 {up|test|down}'; exit 2 }
}
