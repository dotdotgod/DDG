Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

if ($PSVersionTable.PSVersion.Major -lt 7 -or !$IsWindows -or
    [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture -ne 'X64' -or
    [Runtime.InteropServices.RuntimeInformation]::OSArchitecture -ne 'X64') {
    throw 'MSVC bootstrap requires Windows x64 PowerShell 7+'
}
if ([string]::IsNullOrWhiteSpace($env:GITHUB_ENV) -or [string]::IsNullOrWhiteSpace($env:GITHUB_PATH)) {
    throw 'GITHUB_ENV and GITHUB_PATH are required'
}

$programFiles = [Environment]::GetFolderPath([Environment+SpecialFolder]::ProgramFilesX86)
if (!$programFiles) { throw 'Program Files (x86) is required' }
$vswhere = [IO.Path]::GetFullPath((Join-Path $programFiles 'Microsoft Visual Studio\Installer\vswhere.exe'))
if (!(Test-Path -LiteralPath $vswhere -PathType Leaf)) { throw 'Visual Studio Installer vswhere.exe not found' }
$installs = @(& $vswhere -latest -products '*' -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null)
if ($LASTEXITCODE -ne 0 -or $installs.Count -ne 1 -or [string]::IsNullOrWhiteSpace($installs[0]) -or
    ![IO.Path]::IsPathFullyQualified($installs[0]) -or !(Test-Path -LiteralPath $installs[0] -PathType Container)) {
    throw 'vswhere did not return exactly one existing Visual Studio installation'
}
$install = [IO.Path]::TrimEndingDirectorySeparator([IO.Path]::GetFullPath($installs[0]))
$batch = [IO.Path]::GetFullPath((Join-Path $install 'VC\Auxiliary\Build\vcvars64.bat'))
$pwsh = [IO.Path]::GetFullPath((Join-Path $PSHOME 'pwsh.exe'))
$cmd = [IO.Path]::GetFullPath((Join-Path ([Environment]::SystemDirectory) 'cmd.exe'))
foreach ($file in @($batch, $pwsh, $cmd)) {
    # CALL reparses its arguments; do not let the path participate in expansion.
    if ($file -match '[%"\r\n]' -or !(Test-Path -LiteralPath $file -PathType Leaf)) {
        throw 'A required bootstrap executable or batch file was not found at a usable path'
    }
}

$allowlist = @(
    'INCLUDE', 'EXTERNAL_INCLUDE', 'LIB', 'LIBPATH',
    'WindowsSdkDir', 'WindowsSdkBinPath', 'WindowsSdkVerBinPath', 'WindowsSDKVersion',
    'WindowsSDKLibVersion', 'WindowsLibPath', 'UniversalCRTSdkDir', 'UCRTVersion',
    'VCINSTALLDIR', 'VCToolsInstallDir', 'VCToolsRedistDir', 'VCToolsVersion',
    'VSCMD_ARG_HOST_ARCH', 'VSCMD_ARG_TGT_ARCH', 'VSCMD_VER', 'VSINSTALLDIR',
    'VisualStudioVersion', 'Platform', 'ExtensionSdkDir', 'DevEnvDir',
    'FrameworkDir', 'FrameworkDir64', 'FrameworkVersion', 'FrameworkVersion64',
    'NETFXSDKDir', 'COMMANDPROMPTTYPE'
)
$names = $allowlist + 'PATH'
$prePath = $env:PATH
if ($prePath -match '[\r\n]') { throw 'Inherited PATH contains a newline' }

# Read only named variables, including PATH, from the batch's environment. One
# prefixed base64 record per name preserves embedded newlines for validation.
$child = @'
$ErrorActionPreference = 'Stop'
$encoding = [Text.UnicodeEncoding]::new($false, $false, $true)
foreach ($name in @('__NAMES__')) {
    $value = [string][Environment]::GetEnvironmentVariable($name)
    [Console]::WriteLine(':' + [Convert]::ToBase64String($encoding.GetBytes($value)))
}
'@
$child = $child.Replace('__NAMES__', ($names -join "','"))
$encoding = [Text.UnicodeEncoding]::new($false, $false, $true)
$encoded = [Convert]::ToBase64String($encoding.GetBytes($child))
$marker = 'MSVC_' + [guid]::NewGuid().ToString('N')
$info = [Diagnostics.ProcessStartInfo]::new($cmd)
$info.Arguments = '/d /v:off /c call "{0}" >nul && echo({1}&& "{2}" -NoLogo -NoProfile -NonInteractive -EncodedCommand {3}' -f $batch, $marker, $pwsh, $encoded
$info.UseShellExecute = $false
$info.CreateNoWindow = $true
$info.RedirectStandardOutput = $true
$info.RedirectStandardError = $true
$process = [Diagnostics.Process]::Start($info)
try {
    $discard = $process.StandardError.BaseStream.CopyToAsync([IO.Stream]::Null)
    $output = $process.StandardOutput.ReadToEnd()
    $process.WaitForExit()
    $null = $discard.GetAwaiter().GetResult()
    if ($process.ExitCode -ne 0) { throw 'vcvars64 or its environment reader failed' }
} finally {
    $process.Dispose()
}
$lines = $output -split '\r?\n'
$start = [Array]::IndexOf($lines, $marker)
if ($start -lt 0 -or ($lines.Count - $start) -ne ($names.Count + 2) -or $lines[-1] -cne '') {
    throw 'vcvars64 did not return the expected environment frame'
}
$values = @{}
for ($i = 0; $i -lt $names.Count; $i++) {
    $record = $lines[$start + 1 + $i]
    if ($record -cnotmatch '\A:[A-Za-z0-9+/]*={0,2}\z') { throw 'Invalid MSVC environment record' }
    $value = $encoding.GetString([Convert]::FromBase64String($record.Substring(1)))
    if ($value -match '[\r\n]') { throw "MSVC environment variable $($names[$i]) contains a newline" }
    if (![string]::IsNullOrWhiteSpace($value)) { $values[$names[$i]] = $value }
}
foreach ($name in @('WindowsSdkVerBinPath', 'WindowsSDKVersion', 'VCToolsVersion', 'INCLUDE', 'LIB', 'VCToolsInstallDir', 'PATH')) {
    if (!$values.ContainsKey($name)) { throw "vcvars64 did not set $name" }
}
if ($values['VSCMD_ARG_HOST_ARCH'] -ne 'x64' -or $values['VSCMD_ARG_TGT_ARCH'] -ne 'x64') {
    throw 'vcvars64 did not select x64 host and target'
}
$sdkBin = Join-Path $values['WindowsSdkVerBinPath'] 'x64'
if (!(Test-Path -LiteralPath (Join-Path $sdkBin 'fxc.exe') -PathType Leaf)) { throw 'Windows SDK x64 fxc.exe not found' }

function Get-PathDirectories([string]$PathValue) {
    foreach ($entry in ($PathValue -split ';')) {
        $dir = $entry.Trim().Trim('"')
        if ([IO.Path]::IsPathFullyQualified($dir)) {
            [IO.Path]::TrimEndingDirectorySeparator([IO.Path]::GetFullPath($dir))
        }
    }
}

$comparer = [StringComparer]::OrdinalIgnoreCase
$preDirs = @(Get-PathDirectories $prePath)
$pre = [Collections.Generic.HashSet[string]]::new([string[]]$preDirs, $comparer)
$chosen = [Collections.Generic.HashSet[string]]::new($comparer)
$kits = [IO.Path]::GetFullPath((Join-Path $programFiles 'Windows Kits'))
$psHomeDir = [IO.Path]::TrimEndingDirectorySeparator([IO.Path]::GetFullPath($PSHOME))
$postDirs = @(Get-PathDirectories $values['PATH'])
# Find the last intact inherited PATH block even if vcvars appended directories.
$prefixEnd = -1
for ($start = $postDirs.Count - $preDirs.Count; $start -ge 0; $start--) {
    for ($i = 0; $i -lt $preDirs.Count; $i++) {
        if (!$comparer.Equals($preDirs[$i], $postDirs[$start + $i])) { break }
    }
    if ($i -eq $preDirs.Count) {
        $prefixEnd = $start
        break
    }
}
if ($prefixEnd -lt 0) {
    $prefixEnd = $postDirs.Count
    for ($i = $preDirs.Count - 1; $i -ge 0 -and $prefixEnd -gt 0; $i--) {
        if (!$comparer.Equals($preDirs[$i], $postDirs[$prefixEnd - 1])) { break }
        $prefixEnd--
    }
}
$pathDirs = @(for ($i = 0; $i -lt $postDirs.Count; $i++) {
    $dir = $postDirs[$i]
    $underToolRoot = $dir.StartsWith("$install\", [StringComparison]::OrdinalIgnoreCase) -or
        $dir.StartsWith("$kits\", [StringComparison]::OrdinalIgnoreCase)
    $wasInherited = $pre.Contains($dir)
    if ((!$wasInherited -or ($i -lt $prefixEnd -and $underToolRoot)) -and
        (Test-Path -LiteralPath $dir -PathType Container) -and $chosen.Add($dir)) {
        if (!$comparer.Equals($dir, $psHomeDir) -and (Test-Path -LiteralPath (Join-Path $dir 'pwsh.exe') -PathType Leaf)) {
            throw 'An MSVC PATH directory would shadow the running PowerShell installation'
        }
        $dir
    }
})

# Match the PATH subsequent steps will see, including fallback to inherited dirs.
$effectivePath = $pathDirs + $preDirs
$expectedCl = [IO.Path]::GetFullPath((Join-Path $values['VCToolsInstallDir'] 'bin/Hostx64/x64/cl.exe'))
foreach ($tool in @('cl.exe', 'link.exe', 'dumpbin.exe', 'rc.exe')) {
    $first = $null
    foreach ($dir in $effectivePath) {
        $candidate = Join-Path $dir $tool
        if (Test-Path -LiteralPath $candidate -PathType Leaf) { $first = $candidate; break }
    }
    if (!$first -or !$chosen.Contains([IO.Path]::GetDirectoryName($first)) -or
        ($tool -eq 'cl.exe' -and !$comparer.Equals($first, $expectedCl))) {
        throw "MSVC PATH did not select the expected $tool"
    }
}

$utf8 = [Text.UTF8Encoding]::new($false)
$exports = @(foreach ($name in $allowlist) {
    if ($values.ContainsKey($name)) { "$name=$($values[$name])" }
})
# The runner prepends each GITHUB_PATH line; reverse the write to preserve precedence.
[Array]::Reverse($pathDirs)
[IO.File]::AppendAllLines($env:GITHUB_ENV, [string[]]$exports, $utf8)
[IO.File]::AppendAllLines($env:GITHUB_PATH, [string[]]$pathDirs, $utf8)
Write-Host "MSVC $($values['VCToolsVersion']); Windows SDK $($values['WindowsSDKVersion']); exported variables: $($exports.Count); PATH entries: $($pathDirs.Count)"
