# Builds program.cpp with the runner's service_control.h and delay_load.h and
# runs it with and without its library.
$ErrorActionPreference = 'Stop'
$out = Join-Path ([IO.Path]::GetTempPath()) "neodesk-runner-$([guid]::NewGuid().ToString('N'))"
New-Item -ItemType Directory "$out\app", "$out\elsewhere" | Out-Null
$vs = & "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe" -latest -products * -property installationPath
Set-Content "$out\build.bat" @"
call "$vs\VC\Auxiliary\Build\vcvars64.bat" >nul || exit /b 1
cd /d "$out" || exit /b 1
cl /nologo /LD /MT "$PSScriptRoot\library.cpp" /Fe:app\library.dll /link /IMPLIB:library.lib || exit /b 1
cl /nologo /std:c++17 /W4 /WX /wd4100 /EHsc /MT /DUNICODE /D_UNICODE /DNOMINMAX "$PSScriptRoot\program.cpp" /Fe:app\program.exe /link /SUBSYSTEM:WINDOWS /DELAYLOAD:library.dll library.lib delayimp.lib user32.lib advapi32.lib shell32.lib || exit /b 1
"@
cmd /d /c "$out\build.bat"
if ($LASTEXITCODE) { throw 'The test program does not build' }

$failed = 0
function Check($name, $want, $arguments) {
  $start = @{ FilePath = "$out\app\program.exe"; WorkingDirectory = "$out\elsewhere"; PassThru = $true }
  if ($arguments) { $start.ArgumentList = $arguments }
  $p = Start-Process @start; $box = ''
  for ($i = 0; $i -lt 100 -and -not $p.HasExited; $i++) {
    Start-Sleep -Milliseconds 200; $p.Refresh()
    if (-not $p.HasExited -and $p.MainWindowTitle) { $box = $p.MainWindowTitle; $p.CloseMainWindow() | Out-Null }
  }
  $got = if ($p.HasExited) { "$($p.ExitCode) $box".Trim() } else { $p.Kill(); 'no end' }
  if ($got -ne $want) { $script:failed++ }
  Write-Host "$(if ($got -eq $want) { 'ok  ' } else { 'FAIL' }) ${name}: $got"
}
Check 'the library beside the program is found' '42'
Move-Item "$out\app\library.dll" "$out\elsewhere\library.dll"
# ERROR_BAD_ARGUMENTS, ERROR_SERVICE_DOES_NOT_EXIST, and nothing to remove
Check 'without it, the service step answers' '160' '--service-control'
Check 'without it, a service that is not there does not start' '1060' '--service-control', 'start', 'neodesk-no-such-service'
Check 'without it, a service that is not there is removed' '0' '--service-control', 'remove', 'neodesk-no-such-service'
Check 'without it, a message, and the one in the current folder stays out' "1 The window can't open"
Remove-Item $out -Recurse -Force -ErrorAction SilentlyContinue
if ($failed) { throw "$failed failed" }
