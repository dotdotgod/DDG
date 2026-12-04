# Run after ilammy/msvc-dev-cmd with architecture x64.
param([switch]$UseCache, [string]$OutDir)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true

function Get-VerifiedFile($Url, $Path, $Sha256) {
    Invoke-WebRequest -Uri $Url -OutFile $Path
    if ((Get-FileHash -Algorithm SHA256 $Path).Hash -ne $Sha256) {
        throw "SHA-256 mismatch for $Url"
    }
}

$fxc = Join-Path $env:WindowsSdkVerBinPath 'x64/fxc.exe'
if (!(Test-Path -LiteralPath $fxc -PathType Leaf)) { throw 'Windows SDK x64 fxc.exe not found' }

function Test-X64Archive([string]$Archive) {
    # Archive member boundaries let us reject missing headers, not just wrong machines.
    $headers = & dumpbin.exe /NOLOGO /ARCHIVEMEMBERS /HEADERS $Archive
    $members = 0
    $machineCount = 0
    foreach ($line in $headers) {
        if ($line -match '^\s*Archive member name at [0-9A-F]+:\s*(.+?)\s*$') {
            $metadata = $Matches[1] -in '/', '//', '/SYM64/'
            if ($members -ne $machineCount) { return $false }
            if (!$metadata) { $members++ }
        } elseif ($line -match '^\s*(?:([0-9A-F]+)\s+machine\b|Machine\s*:\s*([0-9A-F]+)\b)') {
            if ($members -ne ($machineCount + 1) -or '8664' -notin @($Matches[1], $Matches[2])) {
                return $false
            }
            $machineCount++
        }
    }
    if ($members -eq 0 -or $members -ne $machineCount) { return $false }
    Write-Host "Verified $members archive members: x64 COFF"
    return $true
}

function Export-BuildEnvironment {
    "GPUI_FXC_PATH=$fxc", "GHOSTTY_VT_LIB_DIR=$lib" | Add-Content -Encoding utf8 -LiteralPath $env:GITHUB_ENV
}

if (!$OutDir) { $OutDir = Join-Path $env:RUNNER_TEMP 'ghostty-vt-msvc/out' }
$lib = Join-Path ([IO.Path]::GetFullPath($OutDir)) 'lib'
$archive = Join-Path $lib 'ghostty-vt-static.lib'
$checksum = "$archive.sha256"
if ($UseCache) {
    $valid = $false
    if ((Test-Path -LiteralPath $archive -PathType Leaf) -and (Test-Path -LiteralPath $checksum -PathType Leaf)) {
        try {
            $expected = Get-Content -Raw -LiteralPath $checksum
            $valid = ($expected -match '\A[0-9A-Fa-f]{64}\s*\z') -and
                ((Get-FileHash -Algorithm SHA256 -LiteralPath $archive).Hash -eq $expected.Trim()) -and
                (Test-X64Archive $archive)
        } catch {
            Write-Warning 'Could not inspect cached Ghostty VT archive'
        }
    }
    if ($valid) {
        Write-Host 'Ghostty VT cache hit'
        Export-BuildEnvironment
        return
    }
    if ((Test-Path -LiteralPath $archive) -or (Test-Path -LiteralPath $checksum)) {
        Write-Warning 'Invalid Ghostty VT cache; rebuilding'
        foreach ($path in @($archive, $checksum)) {
            if (Test-Path -LiteralPath $path -PathType Leaf) { Remove-Item -LiteralPath $path -Force }
        }
    }
}

$root = Join-Path ([IO.Path]::GetTempPath()) "ghostty-vt-$([guid]::NewGuid())"
New-Item -ItemType Directory -Path $root | Out-Null
Push-Location $root
try {
    $zigName = 'zig-x86_64-windows-0.17.1'
    Get-VerifiedFile "https://ziglang.org/download/0.17.1/$zigName.zip" zig.zip b03f477a1943673e02aca0f570e8030dffd536ce1f45cbc4d3326ec31159562e
    Expand-Archive zig.zip -DestinationPath .
    $zig = Join-Path $root "$zigName/zig.exe"

    $release = 'https://release.files.ghostty.org/libghostty-vt/1.0.1'
    Get-VerifiedFile "$release/libghostty-vt-1.0.1.tar.gz" vt.tar.gz 333dfce97641ef9b536bb9e08907ad86abaaada50e8f7417b70d9284adef37aa
    Get-VerifiedFile "$release/libghostty-vt-1.0.1-deps.tar.gz" deps.tar.gz 91a4e10960a52bf5bf4b15aa2a2cddaff8a89d6cd903d3055bda4fd17de3356d
    New-Item -ItemType Directory -Path source, deps | Out-Null
    tar -xzf vt.tar.gz --strip-components 1 -C source
    tar -xzf deps.tar.gz -C deps
    $deps = Join-Path $root 'deps'
    foreach ($candidate in @('p', 'libghostty-vt-1.0.1-deps/p', 'libghostty-vt-1.0.1-deps')) {
        $path = Join-Path $deps $candidate
        if (Test-Path -LiteralPath $path -PathType Container) { $deps = $path; break }
    }
    $out = Join-Path $root 'out'
    Set-Location source
    & $zig build '-Dtarget=x86_64-windows-msvc' '-Demit-lib-vt' '-Demit-exe=false' '-Doptimize=ReleaseFast' '-Dcpu=baseline' --system $deps --prefix $out
    $built = Join-Path $out 'lib/ghostty-vt-static.lib'
    if (!(Test-Path -LiteralPath $built -PathType Leaf) -or !(Test-X64Archive $built)) {
        throw 'Zig did not produce a valid x64 ghostty-vt-static.lib'
    }
    New-Item -ItemType Directory -Force -Path $lib | Out-Null
    Copy-Item -LiteralPath $built -Destination $archive -Force
    if ($UseCache) {
        (Get-FileHash -Algorithm SHA256 -LiteralPath $archive).Hash | Set-Content -Encoding ascii -LiteralPath $checksum
    }
    Export-BuildEnvironment
} finally {
    Pop-Location
    Remove-Item -LiteralPath $root -Recurse -Force
}
