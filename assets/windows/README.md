# Windows MSI producer (T3 → T6)

Use x64 Windows, standalone x64 PowerShell 7.4+ (official MSI or ZIP, not the framework-dependent `dotnet tool` package), .NET with tool roll-forward support, and the x64 MSVC developer environment (`cl.exe` on PATH). The signed-mode verifier loads assembly references from `$PSHOME`. Provision WiX into a private job directory, not globally:

```powershell
$tools = Join-Path $env:RUNNER_TEMP "ddg-wix-$([guid]::NewGuid())"
New-Item -ItemType Directory $tools | Out-Null
$env:DOTNET_CLI_HOME = Join-Path $tools 'dotnet-home'
$env:NUGET_PACKAGES = Join-Path $tools 'nuget'
Push-Location $tools
try {
    dotnet tool install wix --version 5.0.2 --tool-path $tools --allow-roll-forward
    if ($LASTEXITCODE) { throw 'WiX install failed' }
    $wix = Join-Path $tools 'wix.exe'
    & $wix extension add WixToolset.UI.wixext/5.0.2
    if ($LASTEXITCODE) { throw 'WiX UI install failed' }
    $ui = Join-Path $tools '.wix/extensions/WixToolset.UI.wixext/5.0.2/wixext5/WixToolset.UI.wixext.dll'
} finally { Pop-Location }
```

## T6 calls and outputs

`$v` is the release version without `v`. `$build` contains the four Windows x64 executables and the release's `THIRD_PARTY_NOTICES.txt`. `$staged` and `$nativeArtifacts` must be new directories under an existing job-private directory. Each stage publishes its directory only after successful validation, and never overwrites an existing directory.

Before protected signing, use the trusted build runner **without Azure credentials** to run each built executable by absolute path with `--version`. Require exit 0 and the exact single line `ddg <v>`, `ddg-host <v>`, `ddg-terminal-server <v>`, or `ddg-native <v>` respectively. Bind those checked bytes and the notice to the approved build using a filename → SHA-256 map. Transfer the payload and the expected hashes through the approved build's integrity-protected artifact handoff. On the signing runner, verify the exact input file set and SHA-256s against that trusted map in a private directory before calling `Payload`. Abort on mismatch; do not execute downloaded payloads under Azure credentials. The producer does not run the executables, and its post-staging receipt echoes the supplied version rather than proving it.

```powershell
$package = './scripts/release/package-windows-msi.ps1'
$mode = @{ UnsignedDryRun = $true } # CI artifacts only; never a GitHub draft.
& $package -Stage Payload -Version $v -InputDirectory $build -OutputDirectory $staged @mode
# ZIP the normal release members from $staged/payload, not from $build. Never ZIP the receipt.
# For stable releases only:
& $package -Stage Msi -Version $v -InputDirectory $staged -OutputDirectory $nativeArtifacts `
    -WixPath $wix -WixUiExtension $ui @mode
```

- `Payload` emits `payload/{ddg.exe,ddg-host.exe,ddg-terminal-server.exe,ddg-native.exe,THIRD_PARTY_NOTICES.txt}` and `payload.sha256.json` with `version`, `mode` and a `sha256` map (filename → upper-case hex). It accepts stable or prerelease versions. Compare every archived Windows PE to this receipt; do not treat the receipt alone as release authentication.
- `Msi` accepts 3-field stable versions with MSI bounds `255.255.65535`. It verifies the staged inputs, builds `ddg-agents-<version>-windows-x86_64.msi`, verifies its signature policy, and compares its extracted cabinet bytes with the same staged inputs. The per-version MSI must be kept immutable by the release job; a new build gets a distinct ProductCode, and installation over a different ProductCode at the same version is rejected. Repair uses the original artifact.
- `Verify` is read-only: give it the same `-Version`, `-InputDirectory $staged`, `-WixPath $wix`, `-MsiPath <final MSI>` and mode. It rechecks the final file and cabinet, and logs the MSI SHA-256. With `-Sign` it requires only `-SignToolPath`, `-PublisherSubject`, and `-IssuerSha256` (not an Azure login); K1/K2 supply the independently approved public identity pins.

Protected signing mode replaces `$mode` with `@{ Sign = $true; SignToolPath = ...; AzureDlib = ...; SigningEndpoint = ...; SigningAccount = ...; SigningProfile = ...; PublisherSubject = ...; IssuerSha256 = ... }`. T6 provisions a pinned x64 Windows SDK SignTool and Azure Trusted Signing client DLL and logs Azure CLI into the approved account via OIDC before calling the producer. `PublisherSubject` is the exact X.509 subject; `IssuerSha256` is the SHA-256 certificate fingerprint of its direct issuing CA. Supply these as independent protected policy, not from the artifact or by trusting whatever the signing service returns. The producer invokes Azure only in `Payload` (four unsigned inputs, once each) and `Msi` (the final MSI, never the four PEs again). Verification requires `Get-AuthenticodeSignature` status `Valid` and the exact pinned publisher, valid SignTool policy (warnings fail), and independent checks of the embedded SHA-256 Authenticode signature, pinned issuing chain, and bound RFC 3161 timestamp. No production credentials, identity pins, or signing runs are included in T3.

## Moving from the older DDG Agents MSI

The current **DDG** MSI does not automatically upgrade **DDG Agents**, regardless of the old MSI's version or whether setup is run quietly. If Windows Installer identifies **DDG Agents**, setup stops without changing product registration, files (including `%LOCALAPPDATA%\Programs\DDG Agents`), PATH, or user data. Back up your DDG user data, uninstall **DDG Agents** from Windows **Installed apps**, then run the current **DDG** MSI again. If setup cannot identify a related product, check the installed DDG entries in **Installed apps** before retrying; do not remove a product based on that error alone. Leftover registry keys alone do not block a regular **DDG** upgrade.

## Windows CI and hands-on checks

```powershell
& ./scripts/release/test-package-windows-msi.ps1 -DisposableProfile -WixPath $wix -WixUiExtension $ui
# To also test legacy MSI rejection, add -LegacyProducer pointing to the producer script
# from the CI-pinned checkout at 799d2192ef77435a5543149dc055fe15d6ec5711.
```

For just the credential-free signed-status/publisher policy test, run `pwsh -NoProfile -File scripts/release/test-package-windows-msi.ps1 -SignaturePolicyOnly`. This uses mock signature results and does not validate actual signatures or invoke SignTool.

Use a disposable Windows profile/runner only: this test invokes real per-user installation and temporarily sets the profile's registered PATH. It refuses an existing DDG installation or state, restores PATH in `finally`, and retains private logs on failure. Its two versions are real compiled x64 fixture images (including a holder-only process using the terminal image), not DDG PTY fixtures. It checks targeted ICEs, MSI tables, PATH ownership, MSI rollback/repair/uninstall, equal/newer version rejection, and quiet lock failures with an unchanged pending-reboot queue. It verifies the legacy gate order in both compiled MSI sequence tables and, with the pinned producer, checks quiet rejection of older, equal-version, and newer **DDG Agents** registrations without changing the old installation or user state. The ICE91 LocalAppData warning, if emitted, is expected for a per-user-only package; unexpected ICE91 warnings fail. Do not use `-SkipIce` for the CI acceptance run.

V1 still needs a standard Windows account, a fresh logon environment, real DDG PTY/core/holder sessions, and interactive Retry/Cancel. The lock check is a preflight; it does not reserve the executable paths against a process launched after the check. Drain sessions and do not relaunch DDG while setup is running.
