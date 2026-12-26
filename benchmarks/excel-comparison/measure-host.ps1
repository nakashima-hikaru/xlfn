param([Parameter(Mandatory)][string]$Output)
$ErrorActionPreference = 'Stop'
$here = $PSScriptRoot
$source = Join-Path $here 'host-benchmark.cpp'
$temp = if ($env:RUNNER_TEMP) { $env:RUNNER_TEMP } else { [System.IO.Path]::GetTempPath() }
$exe = Join-Path $temp 'xll-bench-host.exe'
$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$vs = & $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
if (-not $vs) { throw 'MSVC not found' }
$vcvars = Join-Path $vs 'VC\Auxiliary\Build\vcvars64.bat'
$build = 'call "' + $vcvars + '" && cl /nologo /std:c++20 /O2 /EHsc "' + $source + '" /Fe:"' + $exe + '" /Fo:"' + $exe + '.obj" user32.lib'
cmd.exe /d /c $build
if ($LASTEXITCODE -ne 0) { throw 'host compilation failed' }
$root = Join-Path $here 'artifacts'
$manifest = Get-Content (Join-Path $root 'manifest.json') -Raw | ConvertFrom-Json
$names = @('xlfn', 'excel_dna', 'excel_dna_managed')
$rows = @()
for ($round = 0; $round -lt 3; ++$round) {
    for ($index = 0; $index -lt $names.Count; ++$index) {
        $name = $names[($index + $round) % $names.Count]
        $xll = Join-Path $root "$name/benchmark.xll"
        $id = "$name-$round"
        $stdout = Join-Path ([System.IO.Path]::GetTempPath()) "$id-out.txt"
        $stderr = Join-Path ([System.IO.Path]::GetTempPath()) "$id-err.txt"
        $p = Start-Process -FilePath $exe -ArgumentList ('"' + $xll + '"') -PassThru -RedirectStandardOutput $stdout -RedirectStandardError $stderr
        $done = $p.WaitForExit(90000)
        if (-not $done) {
            $p.Kill()
            $p.WaitForExit()
        }
        $rows += [ordered]@{
            implementation = $name
            round = $round
            completed = $done
            exit_code = $p.ExitCode
            stdout = (Get-Content $stdout -Raw)
            stderr = (Get-Content $stderr -Raw)
        }
    }
}
[ordered]@{
    scope = 'synthetic host, real registered scalar export'
    commit = $manifest.commit
    run_id = $manifest.run_id
    processor = $env:PROCESSOR_IDENTIFIER
    rows = $rows
} | ConvertTo-Json -Depth 5 | Set-Content -Encoding utf8 $Output
Get-Content $Output
