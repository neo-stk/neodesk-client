# The tests that start a shell or a file helper as another account need SYSTEM
# (the S4U logon) and an account that is no administrator: a scheduled task
# runs them as SYSTEM with a throwaway local account.
#
#   windows-system-tests.ps1 <test binary>
param([Parameter(Mandatory)][string]$exe)
$bytes = New-Object byte[] 24
[Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($bytes)
$password = ConvertTo-SecureString ([Convert]::ToBase64String($bytes) + 'aA1!') -AsPlainText -Force
New-LocalUser -Name ndshell -Password $password -PasswordNeverExpires | Out-Null
Add-LocalGroupMember -Group Users -Member ndshell
Write-Output "Test binary: $exe"
# The account runs the test binary as the helper: Users may read
# its folder and the binary itself
icacls (Split-Path $exe) /grant '*S-1-5-32-545:(OI)(CI)RX' | Out-Null
icacls $exe /grant '*S-1-5-32-545:RX' | Out-Null
if ($LASTEXITCODE -ne 0) { throw "icacls on the test binary: exit code $LASTEXITCODE" }
# SYSTEM writes the output here; the step reads it while it grows
$out = Join-Path $env:RUNNER_TEMP 'system-tests.txt'
$cmd = Join-Path $env:RUNNER_TEMP 'system-tests.cmd'
Remove-Item -Force $out -ErrorAction Ignore
icacls $env:RUNNER_TEMP /grant '*S-1-5-18:(OI)(CI)F' | Out-Null
Set-Content -Encoding ascii -Path $cmd -Value @(
  '@echo off',
  'set NEODESK_TEST_S4U_USER=ndshell',
  "`"$exe`" headless::windows:: server::file_helper::windows:: --test-threads 1 --nocapture > `"$out`" 2>&1",
  "echo EXIT %ERRORLEVEL% >> `"$out`""
)
schtasks /create /tn ndtests /tr $cmd /sc once /st 23:59 /ru SYSTEM /rl HIGHEST /f
if ($LASTEXITCODE -ne 0) { throw "schtasks /create: exit code $LASTEXITCODE" }
schtasks /run /tn ndtests
if ($LASTEXITCODE -ne 0) { throw "schtasks /run: exit code $LASTEXITCODE" }
# The output as far as it is written; cmd may hold the file open
function Read-Output {
  if (-not (Test-Path $out)) { return '' }
  try {
    $stream = [IO.File]::Open($out, 'Open', 'Read', 'ReadWrite')
    try { return (New-Object IO.StreamReader($stream)).ReadToEnd() } finally { $stream.Dispose() }
  } catch { return '' }
}
$until = (Get-Date).AddMinutes(10)
while ((Read-Output) -notmatch '(?m)^EXIT ') {
  if ((Get-Date) -gt $until) {
    Write-Output (Read-Output)
    schtasks /query /tn ndtests /v /fo list
    throw 'the tests as SYSTEM did not end'
  }
  Start-Sleep -Seconds 2
}
$text = Read-Output
Write-Output $text
schtasks /delete /tn ndtests /f | Out-Null
if ($text -notmatch '(?m)^EXIT 0\s*$') { throw 'a test as SYSTEM failed' }
# Every test that needs SYSTEM ran
if ($text -match 'skipped: ') { throw 'a test as SYSTEM skipped' }
if ($text -notmatch 'test result: ok\. [1-9]') { throw 'no test as SYSTEM ran' }
