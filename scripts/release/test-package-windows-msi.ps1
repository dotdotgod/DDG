#Requires -Version 7.4
[CmdletBinding(DefaultParameterSetName = 'Lifecycle')]
param(
    [Parameter(Mandatory, ParameterSetName = 'Lifecycle')][switch]$DisposableProfile,
    [Parameter(Mandatory, ParameterSetName = 'Lifecycle')][string]$WixPath,
    [Parameter(Mandatory, ParameterSetName = 'Lifecycle')][string]$WixUiExtension,
    [Parameter(ParameterSetName = 'Lifecycle')][switch]$SkipIce,
    [Parameter(ParameterSetName = 'Lifecycle')][string]$LegacyProducer,
    [Parameter(Mandatory, ParameterSetName = 'SignaturePolicy')][switch]$SignaturePolicyOnly
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$PSNativeCommandUseErrorActionPreference = $false
$producer = Join-Path $PSScriptRoot 'package-windows-msi.ps1'

function Assert($Condition, [string]$Message) { if (-not $Condition) { throw $Message } }
function Reject([scriptblock]$Command, [string]$Message) {
    try { & $Command } catch { Assert ($_.Exception.Message -like "*$Message*") "Unexpected error: $_"; return }
    throw "Expected failure: $Message"
}

# Exercise the production gate without loading the Windows verifier, signed files or credentials.
& {
    $tokens = $errors = $null
    $ast = [System.Management.Automation.Language.Parser]::ParseFile($producer, [ref]$tokens, [ref]$errors)
    Assert (-not $errors) 'Could not parse the MSI producer.'
    $gate = $ast.Find({ param($node) $node -is [System.Management.Automation.Language.FunctionDefinitionAst] -and
        $node.Name -eq 'Assert-Signature' }, $false)
    Invoke-Expression $gate.Extent.Text
    $Sign = $true
    $SignToolPath = 'not invoked'
    $PublisherSubject = 'CN=Expected Fixture'
    function Get-AuthenticodeSignature([string]$LiteralPath) { $sample }
    function Invoke-Checked { throw 'Reached downstream SignTool check.' }
    $sample = @{ Status = 'HashMismatch'; SignerCertificate = @{ Subject = $PublisherSubject } }
    Reject { Assert-Signature 'fixture.exe' } 'expected Valid'
    $sample.Status = 'Valid'
    $sample.SignerCertificate.Subject = 'CN=Other Fixture'
    Reject { Assert-Signature 'fixture.exe' } 'unexpected publisher'
    $sample.SignerCertificate = $null
    Reject { Assert-Signature 'fixture.exe' } 'unexpected publisher'
    $sample.SignerCertificate = @{ Subject = $PublisherSubject }
    Reject { Assert-Signature 'fixture.exe' } 'Reached downstream SignTool check.'
    Write-Host 'Signed-mode Authenticode status and publisher policy passed.'
}
if ($SignaturePolicyOnly) { return }
if (-not $IsWindows -or -not $DisposableProfile -or [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture -ne 'X64') {
    throw 'Use x64 PowerShell in a disposable Windows profile with no DDG installation.'
}
$compiler = (Get-Command cl.exe -CommandType Application).Source
$WixPath = (Get-Item -LiteralPath $WixPath).FullName
$WixUiExtension = (Get-Item -LiteralPath $WixUiExtension).FullName
$assets = (Get-Item -LiteralPath (Join-Path $PSScriptRoot '../../assets/windows')).FullName
$install = Join-Path $env:LOCALAPPDATA 'Programs/DDG'
$shortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'DDG.lnk'
$ownership = 'Software\DotDotGod\DDG'
$user = [Microsoft.Win32.RegistryKey]::OpenBaseKey('CurrentUser', 'Registry64')
if ((Test-Path -LiteralPath $install) -or (Test-Path -LiteralPath $shortcut) -or $user.OpenSubKey($ownership)) {
    throw 'Refusing to modify a profile with existing DDG files or ownership.'
}
$state = Join-Path $env:LOCALAPPDATA 'ddg'
if (Test-Path -LiteralPath $state) { throw 'Refusing to modify a profile with existing DDG state.' }
$msiOptions = @{ WixPath = $WixPath; WixUiExtension = $WixUiExtension; UnsignedDryRun = $true }
$files = @('ddg.exe', 'ddg-host.exe', 'ddg-terminal-server.exe', 'ddg-native.exe', 'THIRD_PARTY_NOTICES.txt')
$installer = New-Object -ComObject WindowsInstaller.Installer
$envKey = $user.CreateSubKey('Environment')
$previousPath = $envKey.GetValue('Path', $null, 'DoNotExpandEnvironmentNames')
$previousKind = if ($null -ne $previousPath) { $envKey.GetValueKind('Path') }
$work = Join-Path ([IO.Path]::GetTempPath()) "ddg-msi-ci-$([guid]::NewGuid())"
New-Item -ItemType Directory $work | Out-Null
$versions = @('17.23.100', '17.23.101')
$packages = [Collections.Generic.List[string]]::new()
$script:logNumber = 0
$passed = $false

function Hash([string]$Path) { (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash }
function Read-Path { $envKey.GetValue('Path', $null, 'DoNotExpandEnvironmentNames') }
function Read-Owner {
    $key = $user.OpenSubKey($ownership)
    if ($key) {
        try {
            $method = $key.GetValue('InstallMethod'); $dir = $key.GetValue('InstallDir')
            if ($null -ne $method -or $null -ne $dir) { "$method|$dir" }
        } finally { $key.Dispose() }
    }
}
function Read-Queue {
    $key = [Microsoft.Win32.Registry]::LocalMachine.OpenSubKey('SYSTEM\CurrentControlSet\Control\Session Manager')
    try { ConvertTo-Json -Compress -InputObject @($key.GetValue('PendingFileRenameOperations'), $key.GetValue('PendingFileRenameOperations2')) }
    finally { $key.Dispose() }
}
function Read-Msi([string]$Path, [string]$Query, [int]$Columns) {
    $db = $installer.GetType().InvokeMember('OpenDatabase', 'InvokeMethod', $null, $installer, @($Path, 0))
    $view = $null
    try {
        $view = $db.GetType().InvokeMember('OpenView', 'InvokeMethod', $null, $db, @($Query))
        [void]$view.GetType().InvokeMember('Execute', 'InvokeMethod', $null, $view, $null)
        while ($record = $view.GetType().InvokeMember('Fetch', 'InvokeMethod', $null, $view, $null)) {
            try {
                ,@(for ($i = 1; $i -le $Columns; $i++) {
                    $record.GetType().InvokeMember('StringData', 'GetProperty', $null, $record, @($i))
                })
            } finally { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($record) }
        }
    } finally {
        if ($view) { [void][Runtime.InteropServices.Marshal]::ReleaseComObject($view) }
        [void][Runtime.InteropServices.Marshal]::ReleaseComObject($db)
    }
}
function ProductCode([string]$Path) {
    $row = @(Read-Msi $Path 'SELECT `Value` FROM `Property` WHERE `Property` = ''ProductCode''' 1)
    Assert ($row.Count -eq 1 -and $row[0].Count -eq 1 -and $row[0][0] -match '^\{[0-9A-Fa-f-]{36}\}$') "Expected one ProductCode in $Path"
    [string]$row[0][0]
}
function IsInstalled([string]$Code) {
    $installer.GetType().InvokeMember('ProductState', 'GetProperty', $null, $installer, @($Code)) -eq 5
}
function Run-Msi([string]$Operation, [string]$Target, [string]$ErrorText = '') {
    $log = Join-Path $work ('msi-{0:D3}.log' -f (++$script:logNumber))
    $process = Start-Process -FilePath "$env:SystemRoot\System32\msiexec.exe" -ArgumentList @(
        $Operation, "`"$Target`"", '/qn', '/l*v', "`"$log`"") -PassThru -Wait
    $expectedExit = if ($ErrorText) { 1603 } else { 0 }
    if ($process.ExitCode -ne $expectedExit) {
        $logName = [IO.Path]::GetFileName($log)
        $operationName = switch ($Operation) { '/i' { 'install' } '/fa' { 'repair' } '/x' { 'uninstall' } default { 'unknown' } }
        $phase = if ($ErrorText) { 'expected rejection' } elseif ($Target.StartsWith('{')) { 'cleanup' } else { 'lifecycle' }
        $version = $versions | Where-Object { [IO.Path]::GetFileName($Target) -ceq "ddg-agents-$_-windows-x86_64.msi" }
        if (-not $version) { $version = 'unknown' }
        Write-Host "MSI $phase / $operationName / DDG $version ($logName): exit $($process.ExitCode), expected $expectedExit."
        try {
            $marker = '^Action ended [0-9]{1,2}:[0-9]{2}:[0-9]{2}: .*\. Return value 3\.$'
            $failure = Select-String -LiteralPath $log -Pattern $marker -CaseSensitive -Context 4,4 -ErrorAction Stop | Select-Object -First 1
            if ($failure) {
                Write-Host 'First Return value 3 (sanitized context):'
                # Render only bounded identifiers and codes from recognized MSI records, never their message text.
                $identifier = '[A-Za-z0-9_.-]{1,72}'
                $prefix = '^(?:MSI \([cs]\) \([0-9A-Fa-f]{2}:[0-9A-Fa-f]{2}\) \[[0-9]{1,2}:[0-9]{2}:[0-9]{2}:[0-9]{3}\]: )?'
                foreach ($line in ($failure.Context.PreContext + @($failure.Line) + $failure.Context.PostContext)) {
                    if ($line -cmatch "^Action (start|ended) [0-9]{1,2}:[0-9]{2}:[0-9]{2}: ($identifier)\.(?: Return value ([0-5])\.)?$") {
                        $result = if ($Matches.ContainsKey(3)) { " Return value $($Matches[3])." } else { '' }
                        Write-Host "  Action $($Matches[1]): $($Matches[2]).$result"
                    } elseif ($line -cmatch "${prefix}CustomAction ($identifier) returned actual error code ([0-9]{1,10})(?=$|[ \t.(])") {
                        Write-Host "  CustomAction $($Matches[1]) returned actual error code $($Matches[2])"
                    } elseif ($line -cmatch "${prefix}Error ([0-9]{1,10})(?=$|[ \t.:])") {
                        Write-Host "  Error $($Matches[1])"
                    } else {
                        Write-Host '  [log details omitted]'
                    }
                }
            } else {
                Write-Host 'No Return value 3 action record found.'
            }
        } catch {
            Write-Host 'Could not read MSI failure context.'
        }
    }
    if ($ErrorText) {
        Assert ($process.ExitCode -eq 1603) "Expected safe failure, got $($process.ExitCode): $log"
        Assert ((Get-Content -Raw -LiteralPath $log).Contains($ErrorText)) "Expected '$ErrorText': $log"
    } else {
        Assert ($process.ExitCode -eq 0) "Expected success without reboot, got $($process.ExitCode): $log"
    }
}
function Package-Msi([string]$Version, [string]$Stage, [string]$Directory, [string]$Script = $producer) {
    & $Script -Stage Msi -Version $Version -InputDirectory $Stage -OutputDirectory $Directory @msiOptions
    $path = Join-Path $Directory "ddg-agents-$Version-windows-x86_64.msi"
    $packages.Add((ProductCode $path))
    $path
}
function Snapshot {
    $result = [ordered]@{ path = (Read-Path); owner = (Read-Owner); queue = (Read-Queue) }
    foreach ($name in ($files + @('.ddg-msi-managed'))) { $result[$name] = Hash (Join-Path $install $name) }
    $result.shortcut = Hash $shortcut
    $result.markerAttributes = [int](Get-Item -Force -LiteralPath (Join-Path $install '.ddg-msi-managed')).Attributes
    $result | ConvertTo-Json -Compress
}
function Assert-Installed([string]$Version, [string]$Stage, [string]$ExpectedPath) {
    $receipt = Get-Content -Raw -LiteralPath (Join-Path $Stage 'payload.sha256.json') | ConvertFrom-Json -AsHashtable
    foreach ($name in $files) {
        $path = Join-Path $install $name
        Assert ((Hash $path) -ceq $receipt.sha256[$name]) "Installed digest mismatch: $name"
        if ($name.EndsWith('.exe')) { Assert ((& $path --version) -ceq "fixture $Version $name") "Installed version mismatch: $name" }
    }
    Assert ((Read-Path) -ceq $ExpectedPath) 'The registered user PATH differs.'
    Assert ((Read-Owner) -ceq "msi|$install\") 'Canonical x64 HKCU values differ.'
    $marker = Get-Item -Force -LiteralPath (Join-Path $install '.ddg-msi-managed')
    Assert (($marker.Attributes -band [IO.FileAttributes]::ReadOnly) -ne 0) 'Marker is not read-only.'
    $link = (New-Object -ComObject WScript.Shell).CreateShortcut($shortcut)
    Assert ($link.TargetPath -eq (Join-Path $install 'ddg-native.exe')) 'Shortcut points to the wrong executable.'
}

Push-Location -LiteralPath $work
try {
    @'
#define DDG_INSTALLER_VERSION_PREDICATE_ONLY
#include "InstallerChecks.cpp"
#include <cstdio>

int main() {
    const struct { unsigned major, build; bool supported; } cases[] = {
        {6, 9600, false}, {10, 17134, false}, {10, 17762, false},
        {10, 17763, true}, {10, 22000, true}, {11, 0, true},
    };
    for (const auto& test : cases) {
        const auto supported = IsSupportedWindowsVersion(test.major, test.build);
        std::printf("%u/%u: %s%s\n", test.major, test.build, supported ? "supported" : "unsupported",
                    supported == test.supported ? "" : " (unexpected)");
        if (supported != test.supported) return 1;
    }
    return 0;
}
'@ | Set-Content -LiteralPath "$work/os-version-predicate.cpp"
    $predicateTest = Join-Path $work 'os-version-predicate.exe'
    & $compiler /nologo /std:c++17 /W4 /WX /MT "/I$assets" "$work/os-version-predicate.cpp" "/Fe$predicateTest" | Out-Host
    Assert ($LASTEXITCODE -eq 0) 'OS version predicate fixture compilation failed.'
    & $predicateTest | Out-Host
    Assert ($LASTEXITCODE -eq 0) 'OS version predicate boundary check failed.'

    $stages = foreach ($version in $versions) {
        $fixtureInput = Join-Path $work "input-$version"
        New-Item -ItemType Directory $fixtureInput | Out-Null
        foreach ($name in $files[0..3]) {
            @"
#include <windows.h>
#include <cstdio>
#include <cstring>
int main(int argc, char** argv) {
    if (argc == 2 && std::strcmp(argv[1], "--version") == 0) { std::puts("fixture $version $name"); return 0; }
    Sleep(INFINITE);
    return 0;
}
"@ | Set-Content -LiteralPath "$work/fixture.cpp"
            $exe = Join-Path $fixtureInput $name
            & $compiler /nologo /W4 /WX /MT /O2 "$work\fixture.cpp" /link /MACHINE:X64 "/OUT:$exe" | Out-Host
            Assert ($LASTEXITCODE -eq 0) "x64 fixture compilation failed: $name"
        }
        "Fixture notices $version" | Set-Content -LiteralPath (Join-Path $fixtureInput 'THIRD_PARTY_NOTICES.txt')
        $stage = Join-Path $work "payload-$version"
        & $producer -Stage Payload -Version $version -InputDirectory $fixtureInput -OutputDirectory $stage -UnsignedDryRun
        $stage
    }

    foreach ($bad in @('1.2', '01.2.3', '1.2.3.4', 'v1.2.3', '1.2.3-rc.1', '256.0.0', '0.256.0', '0.0.65536')) {
        Reject { & $producer -Stage Msi -Version $bad -InputDirectory $stages[0] -OutputDirectory "$work/bad" @msiOptions } 'MSI requires a stable three-field version'
    }
    Reject { & $producer -Stage Msi -Version $versions[1] -InputDirectory $stages[0] -OutputDirectory "$work/bad" @msiOptions } 'Payload receipt does not match'
    Copy-Item -LiteralPath $stages[0] -Destination "$work/tampered" -Recurse
    Add-Content -LiteralPath "$work/tampered/payload/ddg.exe" -Value tampered
    Reject { & $producer -Stage Msi -Version $versions[0] -InputDirectory "$work/tampered" -OutputDirectory "$work/bad" @msiOptions } 'Staged payload digest mismatch'
    Assert (-not (Test-Path "$work/bad")) 'Invalid input emitted a candidate.'

    $n = Package-Msi $versions[0] $stages[0] "$work/n"
    $next = Package-Msi $versions[1] $stages[1] "$work/next"
    $conflict = Package-Msi $versions[0] $stages[0] "$work/conflict"
    Assert ($packages[0] -ne $packages[2]) 'Same-version conflict fixture did not get a distinct ProductCode.'
    if (-not $SkipIce) {
        & $WixPath msi validate -ice ICE38 -ice ICE43 -wx -intermediateFolder $work $next | Out-Host
        Assert ($LASTEXITCODE -eq 0) 'ICE38/43 failed.'
        # ICE91 deliberately warns about LocalAppData in a per-machine context, which this MSI prohibits.
        $ice91 = & $WixPath msi validate -ice ICE91 -intermediateFolder $work $next 2>&1
        $ice91 | Out-Host
        Assert ($LASTEXITCODE -eq 0) 'ICE91 failed.'
        foreach ($warning in ($ice91 | Where-Object { $_ -match '\bwarning\b' })) {
            Assert ($warning -match "ICE91: The file '(CliExe|HostExe|TerminalExe|NativeExe|NoticesFile|MarkerFile)' will be installed to the per user directory") "Unexpected ICE91 warning: $warning"
        }
    } else { Write-Warning 'ICE checks skipped; this run is not full CI evidence.' }
    & $producer -Stage Verify -Version $versions[1] -InputDirectory $stages[1] -MsiPath $next -WixPath $WixPath -UnsignedDryRun

    # Type 1 is a Binary-table DLL entry point with default immediate/checked execution.
    foreach ($action in @('CheckOsVersion', 'CheckLegacyInstall')) {
        $gate = @(Read-Msi $next ('SELECT `Type`, `Source`, `Target` FROM `CustomAction` WHERE `Action` = ''{0}''' -f $action) 3)
        Assert ($gate.Count -eq 1 -and [int]$gate[0][0] -eq 1 -and
            $gate[0][1] -ceq 'InstallerChecks' -and $gate[0][2] -ceq $action) "Unexpected $action custom action type or entry point."
    }
    $uiSeq = @{}
    foreach ($row in (Read-Msi $next 'SELECT `Action`, `Condition`, `Sequence` FROM `InstallUISequence`' 3)) { $uiSeq[$row[0]] = @($row[1], [int]$row[2]) }
    $seq = @{}
    foreach ($row in (Read-Msi $next 'SELECT `Action`, `Condition`, `Sequence` FROM `InstallExecuteSequence`' 3)) { $seq[$row[0]] = @($row[1], [int]$row[2]) }
    foreach ($table in @($uiSeq, $seq)) {
        Assert ($table.ContainsKey('FindRelatedProducts') -and $table.ContainsKey('CheckLegacyInstall') -and
            $table.ContainsKey('LaunchConditions') -and $table.CheckLegacyInstall[0] -ceq 'NOT Installed' -and
            $table.FindRelatedProducts[1] -gt 0 -and $table.FindRelatedProducts[1] -lt $table.CheckLegacyInstall[1] -and
            $table.CheckLegacyInstall[1] -lt $table.LaunchConditions[1]) 'Expected an install-only legacy gate between FindRelatedProducts and LaunchConditions in both sequences.'
    }
    Assert ($seq.ContainsKey('SelectPath') -and $seq.LaunchConditions[1] -lt $seq.CheckFiles[1] -and
        $seq.CheckFiles[1] -lt $seq.SelectPath[1] -and $seq.SelectPath[1] -lt $seq.RemoveExistingProducts[1]) 'Expected the execute legacy gate before file/PATH checks and product removal.'
    Assert ($uiSeq.ContainsKey('CheckOsVersion') -and $uiSeq.ContainsKey('LaunchConditions') -and
        $uiSeq.CheckOsVersion[0] -ceq 'NOT Installed' -and $uiSeq.CheckOsVersion[1] -gt 0 -and
        $uiSeq.CheckOsVersion[1] -lt $uiSeq.LaunchConditions[1]) 'Expected an install-only UI OS gate before LaunchConditions.'
    Assert ($seq.ContainsKey('CheckOsVersion') -and $seq.ContainsKey('CheckFiles') -and
        $seq.CheckOsVersion[0] -ceq 'NOT Installed' -and $seq.CheckOsVersion[1] -gt 0 -and
        $seq.CheckOsVersion[1] -lt $seq.CheckFiles[1]) 'Expected an install-only execute OS gate before CheckFiles.'
    Assert (($seq.CheckFiles[0] -eq '') -and ($seq.CostFinalize[1] -lt $seq.CheckFiles[1]) -and
        ($seq.CheckFiles[1] -lt $seq.InstallValidate[1]) -and ($seq.InstallInitialize[1] -lt $seq.RemoveExistingProducts[1]) -and
        ($seq.RemoveExistingProducts[1] -lt $seq.ProcessComponents[1])) 'Unexpected preflight/upgrade scheduling.'
    $environment = @(Read-Msi $next 'SELECT `Name`, `Value`, `Component_` FROM `Environment`' 3)
    Assert ($environment.Count -eq 1 -and $environment[0][0] -eq '=-Path' -and
        $environment[0][1] -ceq '[~];[INSTALLFOLDER_WITHOUT_SLASH]' -and $environment[0][2] -eq 'UserPath') 'Unexpected PATH row.'
    Assert (@(Read-Msi $next 'SELECT `Shortcut` FROM `Shortcut`' 1).Count -eq 1) 'Expected one shortcut.'

    New-Item -ItemType Directory -Path $state | Out-Null
    $sentinel = Join-Path $state 'msi-test-sentinel.txt'
    'user state must survive' | Set-Content -LiteralPath $sentinel
    $sentinelHash = Hash $sentinel
    $queue = Read-Queue
    $first = Join-Path $work 'first'
    $last = Join-Path $work 'last'
    $basePath = "$first;$last"
    foreach ($existing in @($install, '%LOCALAPPDATA%\Programs\DDG\')) {
        $externalPath = "$first;$existing;$last"
        $envKey.SetValue('Path', $externalPath, 'ExpandString')
        Run-Msi /i $n
        Assert-Installed $versions[0] $stages[0] $externalPath
        Run-Msi /i $next
        Assert-Installed $versions[1] $stages[1] $externalPath
        Run-Msi /x $next
        Assert ((Read-Path) -ceq $externalPath) 'Uninstall removed an unowned PATH entry.'
    }

    $envKey.SetValue('Path', $basePath, 'ExpandString')
    Run-Msi /i $n
    $nPath = "$basePath;$install"
    Assert-Installed $versions[0] $stages[0] $nPath
    $userEdit = Join-Path $work 'user edit'
    $nPath += ";$userEdit"
    $envKey.SetValue('Path', $nPath, 'ExpandString')
    $before = Snapshot
    Run-Msi /i $conflict 'This DDG version or a newer one is already installed.'
    Assert ((Snapshot) -ceq $before -and -not (IsInstalled $packages[2])) 'Conflicting MSI changed the installation.'

    # Separate native x64 processes, including holder-only, pin the actual installed image paths.
    foreach ($lock in @(@('ddg.exe','cli'), @('ddg-host.exe','host'), @('ddg-terminal-server.exe','core'),
                       @('ddg-terminal-server.exe','holder'), @('ddg-native.exe','gui'))) {
        $held = Start-Process -FilePath (Join-Path $install $lock[0]) -ArgumentList "--$($lock[1])" -PassThru
        try {
            foreach ($attempt in @(@('/i',$next), @('/fa',$n), @('/x',$n))) {
                Run-Msi $attempt[0] $attempt[1] 'DDG setup cannot replace or remove files in use'
                Assert (-not $held.HasExited) "Setup terminated $($lock[1])."
                Assert ((Snapshot) -ceq $before -and (IsInstalled $packages[0]) -and -not (IsInstalled $packages[1])) "Locked $($lock[1]) changed files, PATH, registration or reboot queue."
            }
        } finally {
            if (-not $held.HasExited) { $held.Kill(); $held.WaitForExit() }
            $held.Dispose()
        }
    }

    Remove-Item -LiteralPath (Join-Path $install 'ddg.exe')
    Run-Msi /fa $n
    Assert-Installed $versions[0] $stages[0] $nPath

    $rollback = Join-Path $work 'rollback-fixture'
    New-Item -ItemType Directory -Force -Path "$rollback/scripts/release", "$rollback/assets" | Out-Null
    Copy-Item -LiteralPath $producer -Destination "$rollback/scripts/release"
    Copy-Item -LiteralPath $assets -Destination "$rollback/assets" -Recurse
    $authoring = "$rollback/assets/windows/ddg-agents.wxs"
    (Get-Content -LiteralPath $authoring -Raw).Replace('<InstallExecuteSequence>', @'
    <CustomAction Id="InjectFailure" Error="CI injected failure after removing N." />
    <InstallExecuteSequence>
      <Custom Action="InjectFailure" After="RemoveExistingProducts" />
'@) | Set-Content -LiteralPath $authoring
    $broken = Package-Msi $versions[1] $stages[1] "$work/broken" "$rollback/scripts/release/package-windows-msi.ps1"
    Run-Msi /i $broken 'CI injected failure after removing N.'
    Assert-Installed $versions[0] $stages[0] $nPath
    Assert ((IsInstalled $packages[0]) -and -not (IsInstalled $packages[3])) 'Rollback did not restore the old product.'

    Run-Msi /i $next
    $editedPath = "$basePath;$userEdit"
    Assert-Installed $versions[1] $stages[1] "$editedPath;$install"
    Assert (-not (IsInstalled $packages[0]) -and (IsInstalled $packages[1])) 'Major upgrade did not replace the product registration.'
    $before = Snapshot
    Run-Msi /i $n 'This DDG version or a newer one is already installed.'
    Assert ((Snapshot) -ceq $before) 'Downgrade changed the installation.'
    Run-Msi /x $next
    Assert ((Read-Path) -ceq $editedPath -and -not (Read-Owner) -and -not (Test-Path -LiteralPath $shortcut) -and
        -not (Test-Path -LiteralPath $install) -and -not (IsInstalled $packages[1]) -and (Read-Queue) -ceq $queue) 'Uninstall left owned state or removed unrelated PATH entries.'
    Assert ((Get-Content -LiteralPath (Join-Path $state 'msi-test-sentinel.txt')) -ceq 'user state must survive') 'User data was changed.'
    if ($LegacyProducer) {
        $oldDir = Join-Path $env:LOCALAPPDATA 'Programs/DDG Agents'
        $oldLink = Join-Path ([Environment]::GetFolderPath('Programs')) 'DDG Agents.lnk'
        $oldKey = 'Software\DotDotGod\DDG Agents'
        Assert (-not (Test-Path $oldDir) -and -not (Test-Path $oldLink) -and -not $user.OpenSubKey($oldKey)) 'Legacy installation already exists.'
        $inputDir = Join-Path $work 'legacy-input'
        Copy-Item "$work/input-$($versions[0])" $inputDir -Recurse
        Rename-Item "$inputDir/ddg-host.exe" 'ddg-agents-host.exe'
        Rename-Item "$inputDir/ddg-native.exe" 'ddg-agents-native.exe'
        function Legacy-Snapshot {
            $result = [ordered]@{
                path = Read-Path
                pathKind = [int]$envKey.GetValueKind('Path')
                shortcut = Hash $oldLink
                queue = Read-Queue
            }
            foreach ($file in (Get-ChildItem -LiteralPath $oldDir -File -Force | Sort-Object Name)) {
                $result[$file.Name] = @((Hash $file.FullName), [int]$file.Attributes)
            }
            foreach ($subkey in @($oldKey, "$oldKey\Components")) {
                $key = $user.OpenSubKey($subkey)
                Assert ($null -ne $key) "Missing historical MSI registry key $subkey."
                try {
                    $values = [ordered]@{}
                    foreach ($name in ($key.GetValueNames() | Sort-Object)) {
                        $values[$name] = @($key.GetValue($name, $null, 'DoNotExpandEnvironmentNames'), [int]$key.GetValueKind($name))
                    }
                    $result[$subkey] = $values
                } finally { $key.Dispose() }
            }
            $result | ConvertTo-Json -Compress -Depth 4
        }
        # Compare each historical version against the same current candidate, exercising all three Upgrade rows.
        foreach ($version in @($versions[0], $versions[1], '17.23.102')) {
            $stage = "$work/legacy-stage-$version"
            & $LegacyProducer -Stage Payload -Version $version -InputDirectory $inputDir -OutputDirectory $stage -UnsignedDryRun
            $old = Package-Msi $version $stage "$work/legacy-msi-$version" $LegacyProducer
            $oldCode = $packages[$packages.Count - 1]
            $envKey.SetValue('Path', $basePath, 'ExpandString')
            Run-Msi /i $old
            Assert ((IsInstalled $oldCode) -and (Test-Path "$oldDir/ddg-agents-native.exe") -and
                (Test-Path $oldLink) -and (Read-Path) -ceq "$basePath;$oldDir") 'Legacy install did not match the historical layout.'
            $before = Legacy-Snapshot
            Run-Msi /i $next 'Automatic upgrades from DDG Agents are no longer supported.'
            Assert ((IsInstalled $oldCode) -and -not (IsInstalled $packages[1]) -and (Legacy-Snapshot) -ceq $before -and
                -not (Read-Owner) -and -not (Test-Path -LiteralPath $install) -and -not (Test-Path -LiteralPath $shortcut) -and
                (Hash $sentinel) -ceq $sentinelHash) "Quiet rejection of DDG Agents $version changed files, registration, PATH, HKCU or user state."
            Run-Msi /x $old
            Assert (-not (IsInstalled $oldCode) -and (Read-Path) -ceq $basePath) 'Explicit legacy uninstall failed to clean up registration or PATH.'
        }
        Write-Host 'Quiet older/equal/newer DDG Agents MSI rejection passed.'

        # A stray HKCU key without a legacy MSI registration must not block a current upgrade.
        Assert (-not $user.OpenSubKey($oldKey)) 'Legacy uninstall left the old key; cannot isolate the stale-key control.'
        $stale = $user.CreateSubKey($oldKey)
        try {
            $stale.SetValue('InstallMethod', 'msi')
            $stale.SetValue('InstallDir', "$oldDir\")
            Run-Msi /i $n
            Run-Msi /i $next
            Assert-Installed $versions[1] $stages[1] "$basePath;$install"
            Assert (-not (IsInstalled $packages[0]) -and (IsInstalled $packages[1]) -and
                $stale.GetValue('InstallDir') -ceq "$oldDir\" -and (Hash $sentinel) -ceq $sentinelHash) 'Current upgrade with stale legacy HKCU data did not preserve the expected state.'
            Run-Msi /x $next
            Assert ((Read-Path) -ceq $basePath) 'Current uninstall with stale legacy HKCU data left PATH entries.'
        } finally {
            $stale.Dispose()
            $user.DeleteSubKey($oldKey)
        }
    }
    $passed = $true
    Write-Host 'Windows MSI CI assertions passed.'
} finally {
    Pop-Location
    try {
        foreach ($code in $packages) { if (IsInstalled $code) { Run-Msi /x $code } }
    } finally {
        if ($null -eq $previousPath) { $envKey.DeleteValue('Path', $false) } else { $envKey.SetValue('Path', $previousPath, $previousKind) }
        $envKey.Dispose()
        $user.Dispose()
        if (Test-Path -LiteralPath $state) { Remove-Item -LiteralPath (Join-Path $state 'msi-test-sentinel.txt') -Force -ErrorAction SilentlyContinue }
        if ((Test-Path -LiteralPath $state) -and -not (Get-ChildItem -Force -LiteralPath $state)) { Remove-Item -LiteralPath $state }
        if ($passed) { Remove-Item -LiteralPath $work -Recurse -Force } else { Write-Warning "MSI CI logs retained in $work" }
    }
}
