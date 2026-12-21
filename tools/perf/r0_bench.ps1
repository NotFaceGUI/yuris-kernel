# Phase 6 R0 benchmark runner (release build, Windows PowerShell).
#
# Usage:
#   $env:YURIS_SAMPLE_ERIS_ROOT = "<project-eris>"
#   pwsh tools/perf/r0_bench.ps1 -OutDir target/tmp/p6-r0 -Frames 300 -Rounds 3
#
# Optional:
#   -Desktop              run e2e-present desktop window capture
#   -DesktopFrames 300    host frames for desktop capture
#   -SkipScenarios        skip case --bench-time scenario matrix
#   -StressFrames 30000   run a long resource soak (10 min @ 30 fps) in bench
#
# Outputs (under -OutDir):
#   bench_<tag>_r<N>.{log,json,csv,rss}   raw bench artifacts + RSS samples
#   case_<name>.log                       case --bench-time --perf-probe logs
#   desktop_e2e.{log,csv,jsonl}           desktop e2e-present artifacts
#   scenario_matrix.txt                   scenario -> case mapping / SKIP notes
#
# Notes:
#   - "render=on" headless bench is wgpu-no-present (offscreen render +
#     synchronous readback, no window present).
#   - "render=off" is VM-only (first frame still renders once to seed the
#     cached presentation output; steady ticks skip renderer work).
#   - --perf-probe is a diagnostic switch (default off); it only records
#     counters/timings and never changes semantics.
param(
    [string]$Bin = ".\target\release\yu-cli.exe",
    [string]$ProjectRoot = $env:YURIS_SAMPLE_ERIS_ROOT,
    [string]$OutDir = "target\tmp\p6-r0",
    [int]$Frames = 300,
    [int]$Rounds = 3,
    [switch]$Desktop,
    [int]$DesktopFrames = 300,
    [switch]$SkipScenarios,
    [int]$StressFrames = 0
)

$ErrorActionPreference = "Stop"
if (-not $ProjectRoot) {
    throw "ProjectRoot is empty: set YURIS_SAMPLE_ERIS_ROOT or pass -ProjectRoot <project-eris>"
}
if (-not (Test-Path $Bin)) {
    throw "yu-cli binary not found: $Bin"
}
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
$OutDir = (Resolve-Path $OutDir).Path
$Bin = (Resolve-Path $Bin).Path

function Invoke-Capture {
    param(
        [string]$Tag,
        [string[]]$ArgList,
        [string]$OutBase
    )
    $psi = [System.Diagnostics.ProcessStartInfo]::new()
    $psi.FileName = $Bin
    foreach ($a in $ArgList) { $psi.ArgumentList.Add([string]$a) }
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.UseShellExecute = $false
    $proc = [System.Diagnostics.Process]::Start($psi)
    $outTask = $proc.StandardOutput.ReadToEndAsync()
    $errTask = $proc.StandardError.ReadToEndAsync()
    $wsMax = 0L
    $privMax = 0L
    $wsSum = 0.0
    $privSum = 0.0
    $samples = 0
    while (-not $proc.HasExited) {
        try {
            $proc.Refresh()
            $ws = $proc.WorkingSet64
            $priv = $proc.PrivateMemorySize64
            if ($ws -gt $wsMax) { $wsMax = $ws }
            if ($priv -gt $privMax) { $privMax = $priv }
            $wsSum += $ws
            $privSum += $priv
            $samples += 1
        } catch {}
        Start-Sleep -Milliseconds 100
    }
    $proc.WaitForExit()
    $stdout = $outTask.GetAwaiter().GetResult()
    $stderr = $errTask.GetAwaiter().GetResult()
    $log = Join-Path $OutDir ($OutBase + ".log")
    [System.IO.File]::WriteAllText($log, $stdout + $stderr)
    $rss = Join-Path $OutDir ($OutBase + ".rss")
    $wsAvg = if ($samples -gt 0) { $wsSum / $samples } else { 0 }
    $privAvg = if ($samples -gt 0) { $privSum / $samples } else { 0 }
    [System.IO.File]::WriteAllText(
        $rss,
        "tag=$Tag`nexit=$($proc.ExitCode)`nsamples=$samples`nws_max_bytes=$wsMax`nws_avg_bytes=$([math]::Round($wsAvg))`nprivate_max_bytes=$privMax`nprivate_avg_bytes=$([math]::Round($privAvg))`n"
    )
    if ($proc.ExitCode -ne 0) {
        Write-Warning "$Tag exited with $($proc.ExitCode); see $log"
    }
}

function Invoke-BenchConfig {
    param(
        [string]$Tag,
        [string]$PlanIr,
        [string]$Render,
        [int]$Round
    )
    $base = "bench_${Tag}_r${Round}"
    $json = Join-Path $OutDir ($base + ".json")
    $csv = Join-Path $OutDir ($base + ".csv")
    $args = @(
        "bench", $ProjectRoot,
        "--frames", "$Frames",
        "--skip-wasm", "--skip-server",
        "--plan-ir=$PlanIr",
        "--render=$Render",
        "--perf-probe",
        "--raw-out", $csv,
        "--json-out", $json
    )
    Write-Host "[r0] $base"
    Invoke-Capture -Tag $base -ArgList $args -OutBase $base
}

for ($r = 1; $r -le $Rounds; $r++) {
    # Alternate order each round so thermal/cache drift does not bias one config.
    if ($r % 2 -eq 1) {
        Invoke-BenchConfig -Tag "ref_render" -PlanIr "off" -Render "on" -Round $r
        Invoke-BenchConfig -Tag "ir_render" -PlanIr "on" -Render "on" -Round $r
        Invoke-BenchConfig -Tag "ref_vmonly" -PlanIr "off" -Render "off" -Round $r
        Invoke-BenchConfig -Tag "ir_vmonly" -PlanIr "on" -Render "off" -Round $r
    } else {
        Invoke-BenchConfig -Tag "ir_vmonly" -PlanIr "on" -Render "off" -Round $r
        Invoke-BenchConfig -Tag "ref_vmonly" -PlanIr "off" -Render "off" -Round $r
        Invoke-BenchConfig -Tag "ir_render" -PlanIr "on" -Render "on" -Round $r
        Invoke-BenchConfig -Tag "ref_render" -PlanIr "off" -Render "on" -Round $r
    }
}

$matrix = New-Object System.Collections.Generic.List[string]
$matrix.Add("# Scenario matrix mapping (R0)")
$matrix.Add("# idle-title       -> case save-title-flow")
$matrix.Add("# idle-dialogue    -> case symptom-enter-story")
$matrix.Add("# dialogue-advance -> case save-load-loop")
$matrix.Add("# menu-config      -> case symptom-ingame-config + title-config-back")
$matrix.Add("# save-page        -> case symptom-ingame-save + save-load-loop")
$matrix.Add("# warm-boot        -> bench reboot section")
$matrix.Add("# text-heavy       -> case symptom-enter-story + save-load-loop")
$matrix.Add("# transition-scene -> case title-config-back + first-screen")
$matrix.Add("# movie            -> SKIP: no movie sample scenario in <project-eris>")
$matrix.Add("# emote            -> SKIP: PSB asset exists, no scripted emote scenario in <project-eris>")
if ($StressFrames -gt 0) {
    $matrix.Add("# stress-resource  -> bench --frames $StressFrames (render=on)")
} else {
    $matrix.Add("# stress-resource  -> SKIP: pass -StressFrames 30000 for 10-minute soak")
}

if (-not $SkipScenarios) {
    $cases = @(
        "first-screen",
        "save-title-flow",
        "title-config-back",
        "symptom-enter-story",
        "symptom-ingame-config",
        "symptom-ingame-save",
        "save-load-loop"
    )
    foreach ($case in $cases) {
        $base = "case_$case"
        $args = @(
            "case", $ProjectRoot,
            "--case", $case,
            "--bench-time",
            "--perf-probe"
        )
        Write-Host "[r0] $base"
        Invoke-Capture -Tag $base -ArgList $args -OutBase $base
    }
}

if ($Desktop) {
    $base = "desktop_e2e"
    $csv = Join-Path $OutDir ($base + ".csv")
    $jsonl = Join-Path $OutDir ($base + ".jsonl")
    $args = @(
        "run", $ProjectRoot,
        "--mode", "desktop",
        "--frames", "$DesktopFrames",
        "--no-sound",
        "--frame-stats", $csv,
        "--perf-probe",
        "--log-file", $jsonl,
        "--log-level", "info"
    )
    Write-Host "[r0] $base"
    Invoke-Capture -Tag $base -ArgList $args -OutBase $base
}

if ($StressFrames -gt 0) {
    $base = "bench_stress_${StressFrames}"
    $json = Join-Path $OutDir ($base + ".json")
    $csv = Join-Path $OutDir ($base + ".csv")
    $args = @(
        "bench", $ProjectRoot,
        "--frames", "$StressFrames",
        "--skip-wasm", "--skip-server",
        "--perf-probe",
        "--raw-out", $csv,
        "--json-out", $json
    )
    Write-Host "[r0] $base"
    Invoke-Capture -Tag $base -ArgList $args -OutBase $base
}

$matrixPath = Join-Path $OutDir "scenario_matrix.txt"
[System.IO.File]::WriteAllLines($matrixPath, $matrix)
Write-Host "[r0] done -> $OutDir"
