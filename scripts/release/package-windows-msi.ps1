#Requires -Version 7.4
[CmdletBinding(DefaultParameterSetName = 'DryRun')]
param(
    [Parameter(Mandatory)][ValidateSet('Payload', 'Msi', 'Verify')][string]$Stage,
    [Parameter(Mandatory)][string]$Version,
    [Parameter(Mandatory)][string]$InputDirectory,
    [string]$OutputDirectory,
    [string]$MsiPath,
    [string]$WixPath,
    [string]$WixUiExtension,
    [Parameter(Mandatory, ParameterSetName = 'DryRun')][switch]$UnsignedDryRun,
    [Parameter(Mandatory, ParameterSetName = 'Sign')][switch]$Sign,
    [Parameter(Mandatory, ParameterSetName = 'Sign')][string]$SignToolPath,
    [Parameter(Mandatory, ParameterSetName = 'Sign')][string]$PublisherSubject,
    [Parameter(Mandatory, ParameterSetName = 'Sign')][ValidatePattern('\A[0-9a-fA-F]{64}\z')][string]$IssuerSha256,
    [Parameter(ParameterSetName = 'Sign')][string]$AzureDlib,
    [Parameter(ParameterSetName = 'Sign')][string]$SigningEndpoint,
    [Parameter(ParameterSetName = 'Sign')][string]$SigningAccount,
    [Parameter(ParameterSetName = 'Sign')][string]$SigningProfile
)
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest
$PSNativeCommandUseErrorActionPreference = $false
if (-not ($Sign -or $UnsignedDryRun)) { throw 'Select -Sign or -UnsignedDryRun explicitly.' }

$core = '(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)'
if ($Stage -eq 'Payload') {
    if ($Version -cnotmatch "\A$core(?:-[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?\z") { throw 'Expected a release version without a v prefix.' }
} else {
    if ($Version -cnotmatch "\A$core\z" -or $Matches[1].Length -gt 3 -or $Matches[2].Length -gt 3 -or
        $Matches[3].Length -gt 5 -or [int]$Matches[1] -gt 255 -or [int]$Matches[2] -gt 255 -or [int]$Matches[3] -gt 65535) {
        throw 'MSI requires a stable three-field version within 255.255.65535.'
    }
}
if (-not $IsWindows -or [Runtime.InteropServices.RuntimeInformation]::ProcessArchitecture -ne 'X64') { throw 'Use x64 PowerShell on Windows.' }

$pin = '5.0.2'
$assets = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../../assets/windows'))
$inputs = (Get-Item -LiteralPath $InputDirectory).FullName
$files = [ordered]@{
    'ddg.exe' = 'CliExe'
    'ddg-agents-host.exe' = 'HostExe'
    'ddg-terminal-server.exe' = 'TerminalExe'
    'ddg-agents-native.exe' = 'NativeExe'
    'THIRD_PARTY_NOTICES.txt' = 'NoticesFile'
}
$mode = if ($Sign) { 'sign' } else { 'unsigned-dry-run' }
$receiptName = 'payload.sha256.json'
$msiName = "ddg-agents-$Version-windows-x86_64.msi"

function Invoke-Checked([string]$Tool, [string[]]$Arguments) {
    & $Tool @Arguments | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "$Tool failed (exit $LASTEXITCODE)." }
}

function Get-RegularFile([string]$Path) {
    $item = Get-Item -LiteralPath $Path
    if ($item -isnot [IO.FileInfo] -or $item.Length -eq 0 -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Expected a non-empty regular file: $Path"
    }
    $item.FullName
}

function Get-Sha256([string]$Path) { (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash }

function Assert-X64Pe([string]$Path) {
    $reader = [IO.BinaryReader]::new([IO.File]::OpenRead($Path))
    try {
        if ($reader.ReadUInt16() -ne 0x5a4d) { throw "Not a PE: $Path" }
        $reader.BaseStream.Position = 0x3c
        $reader.BaseStream.Position = $reader.ReadUInt32()
        if ($reader.ReadUInt32() -ne 0x4550 -or $reader.ReadUInt16() -ne 0x8664) { throw "Not x64 PE: $Path" }
        $reader.BaseStream.Position += 14
        $optionalSize = $reader.ReadUInt16()
        $flags = $reader.ReadUInt16()
        if ($optionalSize -lt 112 -or ($flags -band 0x2002) -ne 0x0002 -or $reader.ReadUInt16() -ne 0x20b) {
            throw "Not an x64 PE32+ executable: $Path"
        }
    } finally { $reader.Dispose() }
}

function Assert-Signature([string]$Path) {
    $signature = Get-AuthenticodeSignature -LiteralPath $Path
    if (-not $Sign) {
        if ($signature.Status -ne 'NotSigned') { throw "Expected unsigned dry-run input: $Path" }
        return
    }
    if ($signature.Status -ne 'Valid') { throw "Get-AuthenticodeSignature returned $($signature.Status) for $Path; expected Valid." }
    if (-not $signature.SignerCertificate -or $signature.SignerCertificate.Subject -cne $PublisherSubject) {
        throw "Get-AuthenticodeSignature reported an unexpected publisher for $Path."
    }
    Invoke-Checked $SignToolPath @('verify', '/pa', '/all', '/tw', '/v', $Path)
    [DdgAuthenticode]::Verify($Path, $PublisherSubject, $IssuerSha256.ToUpperInvariant())
}

function Invoke-AzureSign([string]$Path) {
    if ((Get-AuthenticodeSignature -LiteralPath $Path).Status -ne 'NotSigned') { throw "Refusing to re-sign: $Path" }
    Invoke-Checked $SignToolPath @('sign', '/fd', 'SHA256', '/tr', 'http://timestamp.acs.microsoft.com',
        '/td', 'SHA256', '/dlib', $AzureDlib, '/dmdf', $metadata, $Path)
}

if ($Sign) {
    $SignToolPath = Get-RegularFile $SignToolPath
    if ([string]::IsNullOrWhiteSpace($PublisherSubject)) { throw 'Expected the independently pinned publisher subject.' }
    if (-not ('DdgAuthenticode' -as [type])) {
        $assemblies = @('System.Security.Cryptography.Pkcs.dll', 'System.Formats.Asn1.dll', 'System.Security.Cryptography.dll',
            'System.Security.Cryptography.X509Certificates.dll', 'System.Runtime.InteropServices.dll', 'System.Runtime.Numerics.dll',
            'System.Collections.NonGeneric.dll') | ForEach-Object { Join-Path $PSHOME $_ }
        foreach ($assembly in $assemblies) {
            if (-not (Test-Path -LiteralPath $assembly -PathType Leaf)) {
                throw "Signed mode requires the standalone PowerShell distribution (MSI or ZIP), not the dotnet tool; missing $assembly."
            }
        }
        Add-Type -AssemblyName System.Security.Cryptography.Pkcs, System.Formats.Asn1
        Add-Type -Path (Join-Path $assets 'Authenticode.cs') -ReferencedAssemblies $assemblies
    }
    if ($Stage -ne 'Verify') {
        $AzureDlib = Get-RegularFile $AzureDlib
        if ($SigningEndpoint -cnotmatch '\Ahttps://[a-z0-9-]+\.codesigning\.azure\.net/?\z' -or
            $SigningAccount -notmatch '\A[a-z0-9-]+\z' -or $SigningProfile -notmatch '\A[a-z0-9-]+\z') {
            throw 'Supply the approved Azure signing endpoint, account and certificate profile.'
        }
    }
}

if ($Stage -ne 'Payload') {
    $WixPath = Get-RegularFile $WixPath
    $wixVersion = & $WixPath --version
    if ($LASTEXITCODE -ne 0 -or $wixVersion -notmatch "\A$([regex]::Escape($pin))\+") { throw "WiX $pin is required." }
    if ($Stage -eq 'Msi') {
        $WixUiExtension = Get-RegularFile $WixUiExtension
        if ([Diagnostics.FileVersionInfo]::GetVersionInfo($WixUiExtension).FileVersion -ne "$pin.0") { throw "WiX UI extension $pin is required." }
        $compiler = (Get-Command cl.exe -CommandType Application).Source
    }
}

if ($Stage -eq 'Verify') {
    $MsiPath = Get-RegularFile $MsiPath
    if ([IO.Path]::GetFileName($MsiPath) -cne $msiName) { throw "Expected $msiName." }
    $parent = [IO.Path]::GetTempPath()
} else {
    if ([string]::IsNullOrWhiteSpace($OutputDirectory)) { throw 'Supply a new -OutputDirectory.' }
    $output = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($OutputDirectory)
    if (Test-Path -LiteralPath $output) { throw "Refusing to replace $output." }
    $parent = (Get-Item -LiteralPath (Split-Path -Parent $output)).FullName
}
$work = Join-Path $parent ".ddg-msi-$([guid]::NewGuid())"
$publish = Join-Path $work 'publish'
New-Item -ItemType Directory -Path $work | Out-Null
Push-Location -LiteralPath $work
try {
    $metadata = Join-Path $work 'azure.json'
    if ($Sign -and $Stage -ne 'Verify') {
        # The protected job logs Azure CLI in with OIDC. Do not fall back to ambient identities.
        @{
            Endpoint = $SigningEndpoint; CodeSigningAccountName = $SigningAccount; CertificateProfileName = $SigningProfile
            ExcludeCredentials = @('EnvironmentCredential', 'WorkloadIdentityCredential', 'ManagedIdentityCredential',
                'SharedTokenCacheCredential', 'VisualStudioCredential', 'VisualStudioCodeCredential', 'AzurePowerShellCredential',
                'AzureDeveloperCliCredential', 'InteractiveBrowserCredential', 'BrokerCredential')
        } | ConvertTo-Json | Set-Content -LiteralPath $metadata -Encoding utf8
    }

    if ($Stage -eq 'Payload') {
        $payload = Join-Path $publish 'payload'
        New-Item -ItemType Directory -Path $payload -Force | Out-Null
        $hashes = [ordered]@{}
        foreach ($name in $files.Keys) {
            $path = Join-Path $payload $name
            Copy-Item -LiteralPath (Get-RegularFile (Join-Path $inputs $name)) -Destination $path
            if ($name.EndsWith('.exe')) {
                Assert-X64Pe $path
                if ($Sign) { Invoke-AzureSign $path }
                Assert-Signature $path
            }
            $hashes[$name] = Get-Sha256 $path
        }
        [ordered]@{ version = $Version; mode = $mode; sha256 = $hashes } | ConvertTo-Json |
            Set-Content -LiteralPath (Join-Path $publish $receiptName) -Encoding utf8
    } else {
        $receipt = Get-Content -Raw -LiteralPath (Get-RegularFile (Join-Path $inputs $receiptName)) | ConvertFrom-Json -AsHashtable
        if ($receipt.version -cne $Version -or $receipt.mode -cne $mode -or $receipt.sha256.Count -ne $files.Count) {
            throw 'Payload receipt does not match the requested version, mode and file set.'
        }
        $payload = Join-Path $work 'payload'
        New-Item -ItemType Directory -Path $payload | Out-Null
        foreach ($name in $files.Keys) {
            $path = Join-Path $payload $name
            Copy-Item -LiteralPath (Get-RegularFile (Join-Path $inputs "payload/$name")) -Destination $path
            if ((Get-Sha256 $path) -cne $receipt.sha256[$name]) { throw "Staged payload digest mismatch: $name" }
            if ($name.EndsWith('.exe')) { Assert-X64Pe $path; Assert-Signature $path }
        }
        if ($Stage -eq 'Msi') {
            New-Item -ItemType Directory -Path $publish | Out-Null
            $MsiPath = Join-Path $publish $msiName
            Invoke-Checked $compiler @('/nologo', '/std:c++17', '/EHsc', '/W4', '/WX', '/O2', '/MT', '/LD',
                (Join-Path $assets 'InstallerChecks.cpp'), '/link', '/MACHINE:X64', 'msi.lib', 'rstrtmgr.lib', 'advapi32.lib',
                "/OUT:$work\InstallerChecks.dll")
            Invoke-Checked $WixPath @('build', '-arch', 'x64', '-ext', $WixUiExtension, '-intermediateFolder', $work,
                '-pdbtype', 'none', '-d', "Version=$Version", '-d', "Payload=$payload", '-d', "Work=$work",
                (Join-Path $assets 'ddg-agents.wxs'), '-out', $MsiPath)
            if ($Sign) { Invoke-AzureSign $MsiPath }
        }
        Assert-Signature $MsiPath
        $extract = Join-Path $work 'extract'
        $unbound = Join-Path $work 'unbound.wxs'
        Invoke-Checked $WixPath @('msi', 'decompile', '-sui', '-x', $extract, '-intermediateFolder', $work,
            '-out', $unbound, $MsiPath)
        [xml]$database = Get-Content -Raw -LiteralPath $unbound
        $package = $database.DocumentElement.Package
        if (-not $package -or $package.GetAttribute('Version') -cne $Version -or $package.GetAttribute('Name') -cne 'DDG Agents' -or
            $package.GetAttribute('UpgradeCode') -ne '{37511782-5493-4CF8-865B-1E5947A37E78}') { throw 'Unexpected MSI product or version.' }
        $cabFiles = Join-Path $extract 'File'
        if (@(Get-ChildItem -LiteralPath $cabFiles -Force).Count -ne ($files.Count + 1)) { throw 'Unexpected MSI cabinet file set.' }
        foreach ($name in $files.Keys) {
            if ((Get-Sha256 (Join-Path $cabFiles $files[$name])) -cne $receipt.sha256[$name]) { throw "MSI cabinet digest mismatch: $name" }
        }
        if ((Get-Sha256 (Join-Path $cabFiles 'MarkerFile')) -cne (Get-Sha256 (Join-Path $assets 'msi-managed.txt'))) {
            throw 'MSI marker digest mismatch.'
        }
    }
    if ($Stage -ne 'Verify') {
        [IO.Directory]::Move($publish, $output)
        Write-Host "Created $output ($mode)."
    } else {
        Write-Host "Verified $MsiPath ($mode, SHA-256 $(Get-Sha256 $MsiPath))."
    }
} finally {
    Pop-Location
    Remove-Item -LiteralPath $work -Recurse -Force
}
