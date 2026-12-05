# Run every TLA+ model in this directory.
# Requires a JDK (11+). Downloads tla2tools.jar on first use.

param(
    [string]$Jar = (Join-Path $env:TEMP 'tla2tools.jar')
)

$ErrorActionPreference = 'Stop'
$specDir = Join-Path $PSScriptRoot 'specs'

if (-not (Test-Path $Jar)) {
    Write-Host "downloading tla2tools.jar -> $Jar"
    Invoke-WebRequest -Uri 'https://github.com/tlaplus/tlaplus/releases/latest/download/tla2tools.jar' -OutFile $Jar
}

# name, spec, cfg, expected: pass | violated
$cases = @(
    @('DurableTurn',           'DurableTurn.tla',      'DurableTurn.cfg',           'pass'),
    @('ExecutionLedger',       'ExecutionLedger.tla',  'ExecutionLedger.cfg',       'pass'),
    @('TeamBoard',             'TeamBoard.tla',        'TeamBoard.cfg',             'pass'),
    @('SubagentTask',          'SubagentTask.tla',     'SubagentTask.cfg',          'pass'),
    @('SkillCurator',          'SkillCurator.tla',     'SkillCurator.cfg',          'pass'),
    @('GracefulShutdown',      'GracefulShutdown.tla', 'GracefulShutdown.cfg',      'pass'),
    @('AcpForwarder',          'AcpForwarder.tla',     'AcpForwarder.cfg',          'pass'),
    @('AcpTurn',               'AcpTurn.tla',          'AcpTurn.cfg',               'pass'),
    @('AcpTurn/immediate',     'AcpTurn.tla',          'AcpTurnImmediate.cfg',      'pass'),

    @('DurableTurn/cancel',    'DurableTurn.tla',      'DurableTurnFindings.cfg',   'pass'),
    @('DurableTurn/waiting',   'DurableTurn.tla',      'DurableTurnWaiting.cfg',    'pass'),
    @('ExecutionLedger/finish','ExecutionLedger.tla',  'ExecutionLedgerFindings.cfg','pass'),
    @('TeamBoard/plan',        'TeamBoard.tla',        'TeamBoardFindings.cfg',     'violated'),
    @('TeamBoard/approved',    'TeamBoard.tla',        'TeamBoardApproved.cfg',     'violated'),
    @('TeamBoard/lead',        'TeamBoard.tla',        'TeamBoardLead.cfg',         'violated'),
    @('TeamBoard/teamDone',    'TeamBoard.tla',        'TeamBoardDone.cfg',         'violated'),
    @('SubagentTask/interrupted', 'SubagentTask.tla',     'SubagentTaskFindings.cfg',  'violated'),
    @('SkillCurator/archive',  'SkillCurator.tla',     'SkillCuratorFindings.cfg',  'violated'),
    @('Shutdown/terminated',   'GracefulShutdown.tla', 'GracefulShutdownFindings.cfg','pass'),
    @('AcpForwarder/dup',      'AcpForwarder.tla',     'AcpForwarderFindings.cfg',  'violated'),
    @('AcpTurn/graceful',      'AcpTurn.tla',          'AcpTurnFindings.cfg',       'violated')
)

$failed = 0
foreach ($c in $cases) {
    $name, $spec, $cfg, $expected = $c
    $meta = Join-Path $specDir ("states/" + ($name -replace '[^A-Za-z0-9]', '_'))
    $out = & java -XX:+UseParallelGC -cp $Jar tlc2.TLC -cleanup -metadir $meta -config (Join-Path $specDir $cfg) -workers 4 (Join-Path $specDir $spec) 2>&1 | Out-String
    $passed = $out -match 'Model checking completed\. No error has been found'
    $violated = $out -match 'Invariant (\w+) is violated'
    if ($expected -eq 'pass' -and $passed) {
        Write-Output "PASS  $name"
    } elseif ($expected -eq 'violated' -and ($out -match 'Invariant (\w+) is violated')) {
        Write-Output "FOUND $name -> $($Matches[1]) violated (expected)"
    } else {
        $failed++
        Write-Output "FAIL  $name (expected $expected)"
        ($out -split '\r?\n' | Select-Object -Last 8) | ForEach-Object { Write-Output "      $_" }
    }
}

if ($failed -gt 0) {
    Write-Output "$failed case(s) did not match the expected outcome."
    exit 1
}
Write-Output 'All models and probes behaved as documented.'
