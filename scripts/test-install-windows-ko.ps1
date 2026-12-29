# Run with both Windows PowerShell 5.1 and pwsh. No network, user registry or Start menu.
param([switch]$Packaged)

$ErrorActionPreference = "Stop"
if ($Packaged) {
    . "$PSScriptRoot\..\dist\install-windows-ko.ps1"
} else {
    . "$PSScriptRoot\install-windows-ko.ps1"
}

function Assert($Condition, $Message) {
    if (!$Condition) { throw $Message }
}

function Assert-Fails([scriptblock]$Action, $Expected) {
    $message = ""
    try { & $Action } catch { $message = $_.Exception.Message }
    Assert ($message.Contains($Expected)) "Expected '$Expected', got '$message'."
}

$tmp = Join-Path ([IO.Path]::GetTempPath()) "herdr ko test $([guid]::NewGuid().ToString('N'))"
$source = Join-Path $tmp "herdr-app"
$dest = Join-Path $tmp "Programs\herdr-app"
$asset = "herdr-app-ko-windows-x86_64.tar.gz"
$localArchive = Join-Path $tmp $asset
$localManifest = Join-Path $tmp "ko-win-manifest.json"
$tar = Join-Path $env:SystemRoot "System32\tar.exe"
$baseUrl = "https://github.com/dielenol/herdr-app/releases/download"
$immutable = "ko-win-v0.1.21-aaaaaaaaaaaa"
$doc = @{
    target = "windows-x86_64"; asset = $asset; url = "$baseUrl/$immutable/$asset"; release_tag = $immutable
    commit = ("a" * 40); version = "0.1.21"; core_min = "0.1.11"; sha256 = ""
}
$script:downloads = @()
$script:manifestError = $null
$script:pathKind = [Microsoft.Win32.RegistryValueKind]::ExpandString
$script:registered = @()
$script:coreAttempts = 0
$script:coreChecks = 0
$script:coreVersion = $null
$script:nextCore = [version]"0.1.12"

function Write-TestArchive {
    & $tar -czf $localArchive -C $tmp herdr-app
    if ($LASTEXITCODE) { throw "Could not create test archive." }
    $doc.sha256 = Get-HerdrKoHash $localArchive
    $doc | ConvertTo-Json | Set-Content -LiteralPath $localManifest -Encoding UTF8
}

function Invoke-WebRequest([switch]$UseBasicParsing, $Uri, $OutFile) {
    Assert $UseBasicParsing "UseBasicParsing missing for app download"
    $script:downloads += $Uri
    if ($script:manifestError -and $Uri.EndsWith("/ko-win-manifest.json")) {
        throw $script:manifestError
    }
    if ($Uri.EndsWith("/ko-win-manifest.json") -or $Uri.EndsWith("/previous-ko-win-manifest.json")) {
        Copy-Item -LiteralPath $localManifest -Destination $OutFile
    } elseif ($Uri.EndsWith("/$asset")) {
        Copy-Item -LiteralPath $localArchive -Destination $OutFile
    } else { throw "Unexpected URL $Uri" }
}

function Get-HerdrKoUserPathKind { return $script:pathKind }

function Register-HerdrKoApp($Directory) {
    $script:registered += $Directory
    if ($script:failRegistration) { throw "injected registration failure" }
}

function Get-Process($Name, $ErrorAction) {
    $script:processChecks++
    if ($script:runningPath -and $script:processChecks -ge $script:runningAfter) {
        [pscustomobject]@{ Path = $script:runningPath }
    }
}

function Test-CoreStderr {
    # Call a native process with redirected stderr under the installer's Stop policy.
    if ($env:OS -eq "Windows_NT") {
        $binary = Join-Path $tmp "warn.cmd"
        [IO.File]::WriteAllLines($binary, [string[]]@("@echo off", "echo warning 1>&2", "echo hc 0.1.13", "exit /b 0"))
    } else {
        $binary = Join-Path $tmp "warn.sh"
        [IO.File]::WriteAllLines($binary, [string[]]@("#!/bin/sh", "echo warning >&2", "echo hc 0.1.13"))
        & /bin/chmod +x $binary
    }
    Assert ((Invoke-HerdrKoCoreVersion $binary) -ceq "hc 0.1.13") "stderr hid a successful --version"
    Assert ($ErrorActionPreference -eq "Stop") "Core version check changed the caller's error policy"
}

function Test-CoreDiscovery {
    # Exercise the real search and parser. Only the external program is a fixture.
    function Invoke-HerdrKoCoreVersion($Binary) { return [IO.File]::ReadAllText($Binary) }
    $names = "HERDR_APP_HOME", "USERPROFILE", "LOCALAPPDATA", "Path", "HC_INSTALL_DIR"
    $saved = @{}
    foreach ($name in $names) { $saved[$name] = [Environment]::GetEnvironmentVariable($name) }
    try {
        $env:HERDR_APP_HOME = Join-Path $tmp "settings"
        $env:USERPROFILE = Join-Path $tmp "profile"
        $env:LOCALAPPDATA = Join-Path $tmp "local-core"
        $env:HC_INSTALL_DIR = Join-Path $tmp "ignored"
        $bin = Join-Path $tmp "core-path"
        $programs = Join-Path $env:LOCALAPPDATA "Programs\herdr-core"
        $cargo = Join-Path $env:USERPROFILE ".cargo\bin"
        foreach ($root in $bin, $programs, $cargo, $env:HC_INSTALL_DIR, $env:HERDR_APP_HOME) {
            [IO.Directory]::CreateDirectory($root) | Out-Null
        }
        $env:Path = 'bad"entry;' + $bin
        [IO.File]::WriteAllText((Join-Path $env:HC_INSTALL_DIR "hc.exe"), "hc 9.9.9")
        Assert ($null -eq (Get-HerdrKoCoreVersion)) "HC_INSTALL_DIR is not an app search directory"
        [IO.File]::WriteAllText((Join-Path $cargo "hc.exe"), "hc 0.1.9")
        Assert ((Get-HerdrKoCoreVersion) -eq [version]"0.1.9") "Cargo fallback not found"
        [IO.File]::WriteAllText((Join-Path $programs "herdr-core.exe"), "hc 0.1.10")
        [IO.File]::WriteAllText((Join-Path $bin "hc.exe"), "unrelated 0.1.99")
        Assert ((Get-HerdrKoCoreVersion) -eq [version]"0.1.10") "Programs fallback or hc prefix ignored"
        [IO.File]::WriteAllText((Join-Path $bin "hc.exe"), "  hc 0.1.11-beta.2+win  ")
        Assert ((Get-HerdrKoCoreVersion) -eq [version]"0.1.11") "Prerelease or PATH priority ignored"
        [IO.File]::WriteAllText((Join-Path $bin "herdr-core.exe"), "hc 0.1.12")
        Assert ((Get-HerdrKoCoreVersion) -eq [version]"0.1.12") "herdr-core.exe should win within a directory"
        $quoted = Join-Path $tmp "Herdr;Tools"
        [IO.Directory]::CreateDirectory($quoted) | Out-Null
        [IO.File]::WriteAllText((Join-Path $quoted "hc.exe"), "hc 0.1.8")
        $env:Path = '"' + $quoted + '";' + $bin
        Assert ((Get-HerdrKoCoreVersion) -eq [version]"0.1.8") "Quoted PATH was split at an embedded semicolon"
        [IO.File]::WriteAllText((Join-Path $env:HERDR_APP_HOME "settings.json"), '{"core":"~/.cargo/bin/hc.exe"}')
        Assert ((Get-HerdrKoCoreVersion) -eq [version]"0.1.9") "settings.json core ignored"
    } finally {
        foreach ($name in $names) { [Environment]::SetEnvironmentVariable($name, $saved[$name]) }
    }
}

function Invoke-RestMethod([switch]$UseBasicParsing, $Uri) {
    Assert $UseBasicParsing "UseBasicParsing missing for core download"
    Assert ($Uri -ceq "https://releases.herdr.dev/core/install.ps1") "Unexpected core URL"
    Assert (!$env:HERDR_RELEASES_URL) "Non-official core server inherited"
    $script:coreAttempts++
    return '$script:coreVersion = $script:nextCore'
}

$originalServer = $env:HERDR_RELEASES_URL
$originalVersion = $env:HC_VERSION
try {
    $env:HC_VERSION = $null
    [IO.Directory]::CreateDirectory($tmp) | Out-Null
    if ($Packaged) {
        # Exercise the shipped script and Python USTAR archive, including the sibling manifest and System32 tar.
        $root = Split-Path -Parent $PSScriptRoot
        Install-HerdrKo $Tag $baseUrl (Join-Path $root "dist\$asset") $dest -SkipCore
        $sources = @{
            "herdr-app.exe" = "target\release\herdr-app.exe"
            "herdr-app.svg" = "assets\icons\herdr-ui-icon-clean.svg"
            "LICENSE" = "LICENSE"
            "THIRD-PARTY-NOTICES" = "THIRD-PARTY-NOTICES"
        }
        foreach ($file in $sources.Keys) {
            $expected = Get-HerdrKoHash (Join-Path $root $sources[$file])
            Assert ((Get-HerdrKoHash (Join-Path $dest $file)) -ceq $expected) "Installed package differs at $file"
        }
        Assert (!$script:downloads.Count -and $script:registered.Count -eq 1) "Packaged install did not complete offline"
        Write-Host "Packaged Windows Korean installer checks passed."
        return
    }
    Test-CoreStderr
    Test-CoreDiscovery
    function Get-HerdrKoCoreVersion {
        $script:coreChecks++
        return $script:coreVersion
    }
    New-Item -ItemType Directory -Path $source -Force | Out-Null
    $exe = Join-Path $source "herdr-app.exe"
    [IO.File]::WriteAllText($exe, "abc")
    Assert ((Get-HerdrKoHash $exe) -ceq "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad") "SHA-256 mismatch"
    foreach ($name in "herdr-app.svg", "LICENSE", "THIRD-PARTY-NOTICES") {
        [IO.File]::WriteAllText((Join-Path $source $name), $name)
    }
    Write-TestArchive
    Assert ($Tag -ceq "ko-win-latest" -and $ReleaseBaseUrl -ceq $baseUrl) "Unexpected default release"
    Install-HerdrKo $Tag $ReleaseBaseUrl $null $dest -SkipCore
    Assert ($script:downloads.Count -eq 2 -and $script:downloads[0] -ceq "$baseUrl/ko-win-latest/ko-win-manifest.json" -and
        $script:downloads[1] -ceq "$baseUrl/$immutable/$asset") "Wrong download URLs"
    Assert ($script:coreChecks -eq 0 -and $script:coreAttempts -eq 0) "SkipCore touched the core"
    Assert ($script:registered.Count -eq 1 -and $script:registered[0] -eq $dest) "Registration missed the chosen directory"
    foreach ($file in "herdr-app.exe", "herdr-app.svg", "LICENSE", "THIRD-PARTY-NOTICES") {
        Assert ((Get-HerdrKoHash (Join-Path $source $file)) -eq (Get-HerdrKoHash (Join-Path $dest $file))) "Install lost $file"
    }

    # Pinned older manifests without release_tag remain valid. The rolling pointer always needs one.
    $doc.Remove("release_tag")
    Write-TestArchive
    Install-HerdrKo "ko-win-v1.LOCK" "https://mirror.example/releases/" $null $dest
    Assert ($script:downloads[3] -ceq "https://mirror.example/releases/ko-win-v1.LOCK/$asset") "Mirror or tag ignored"
    Assert ($script:coreAttempts -eq 1 -and $script:coreChecks -eq 2) "Missing core was not installed and rechecked"
    Assert-Fails { Install-HerdrKo "v1" $baseUrl $null $dest } "Invalid ko-win tag"
    Assert-Fails { Install-HerdrKo "ko-win-v1.lock" $baseUrl $null $dest } "Invalid ko-win tag"
    Assert-Fails { Install-HerdrKo "ko-win-../v1" $baseUrl $null $dest } "Invalid ko-win tag"
    Assert-Fails { Install-HerdrKo $Tag "http://mirror.example" $null $dest } "HTTPS"

    $requests = $script:downloads.Count
    Assert-Fails { Install-HerdrKo $Tag $baseUrl $null $dest } "Missing immutable release_tag"
    Assert ($script:downloads.Count -eq ($requests + 1)) "Missing pointer fetched an archive"
    $doc.release_tag = $immutable
    $doc.url = "https://untrusted.invalid/other/repo/$asset"
    Write-TestArchive
    Install-HerdrKo $immutable $baseUrl $null $dest -SkipCore
    Assert ($script:downloads[-1] -ceq "$baseUrl/$immutable/$asset") "Pinned tag ignored"
    foreach ($pinned in "ko-win-other", "ko-win-v0.1.21-AAAAAAAAAAAA") {
        $requests = $script:downloads.Count
        Assert-Fails { Install-HerdrKo $pinned $baseUrl $null $dest } "does not match the requested tag"
        Assert ($script:downloads.Count -eq ($requests + 1)) "Pinned request followed another release"
    }
    $script:manifestError = [Exception]::new("rotating")
    $script:manifestError | Add-Member NoteProperty Response ([pscustomobject]@{ StatusCode = 404 })
    Install-HerdrKo $Tag $baseUrl $null $dest -SkipCore
    Assert ($script:downloads[-2] -ceq "$baseUrl/ko-win-latest/previous-ko-win-manifest.json") "No rollover recovery"
    Assert ($script:downloads[-1] -ceq "$baseUrl/$immutable/$asset") "Immutable release or trusted base ignored"
    $requests = $script:downloads.Count
    Assert-Fails { Install-HerdrKo $immutable $baseUrl $null $dest } "rotating"
    $script:manifestError.Response.StatusCode = 503
    Assert-Fails { Install-HerdrKo $Tag $baseUrl $null $dest } "rotating"
    $script:manifestError = [Exception]::new("DNS failure")
    & {
        Set-StrictMode -Version Latest
        Assert-Fails { Get-HerdrKoPackage $tmp $Tag $baseUrl $null } "DNS failure"
    }
    $script:manifestError = $null
    Assert ($script:downloads.Count -eq ($requests + 3)) "Fallback attempted without a rolling 404"
    foreach ($badTag in "v1", "ko-win-../elsewhere", "ko-win-latest", "ko-win-a.lock") {
        $doc.release_tag = $badTag
        Write-TestArchive
        Assert-Fails { Install-HerdrKo $Tag $baseUrl $null $dest } "Invalid immutable release_tag"
    }
    $doc.release_tag = $immutable
    $beforeLocal = $script:downloads.Count

    $script:coreVersion = [version]"0.1.11"
    Confirm-HerdrKoCore "0.1.11"
    $script:coreVersion = [version]"0.1.101"
    Confirm-HerdrKoCore "0.1.11"
    Assert ($script:coreAttempts -eq 1) "Reinstalled a sufficient core"
    $env:HERDR_RELEASES_URL = "https://test.invalid"
    $script:coreVersion = [version]"0.1.9"
    $env:HC_VERSION = "v0.1.9"
    Assert-Fails { Confirm-HerdrKoCore "0.1.11" } "HC_VERSION pins"
    Assert ($script:coreAttempts -eq 1) "Tried to install a pinned obsolete core"
    $env:HC_VERSION = $null
    Confirm-HerdrKoCore "0.1.11"
    Assert ($script:coreAttempts -eq 2 -and $env:HERDR_RELEASES_URL -eq "https://test.invalid") "Old core or caller environment mishandled"
    $script:nextCore = $null
    Assert-Fails { Confirm-HerdrKoCore "0.2.0" } "needs hc 0.2.0"
    Assert-Fails { Confirm-HerdrKoCore "0.2.0" } "-SkipCore"
    $env:HERDR_RELEASES_URL = $originalServer

    [IO.File]::WriteAllText($exe, "second build")
    Write-TestArchive
    Install-HerdrKo $Tag $ReleaseBaseUrl $localArchive $dest -SkipCore
    Assert ($script:downloads.Count -eq $beforeLocal) "Local archives should use their sibling manifest"
    Assert ((Get-Content -LiteralPath "$dest\herdr-app.exe" -Raw) -eq "second build") "Replacement failed"
    Assert (@(Get-ChildItem -LiteralPath (Split-Path $dest)).Count -eq 1) "Unexpected install residue"
    $localRoot = $env:LOCALAPPDATA
    try {
        $env:LOCALAPPDATA = Join-Path $tmp "Local"
        Install-HerdrKo $Tag $ReleaseBaseUrl $localArchive $null -SkipCore
        $default = Join-Path $env:LOCALAPPDATA "Programs\herdr-app"
        Assert ($script:registered[-1] -eq $default -and (Test-Path -LiteralPath "$default\herdr-app.exe")) "Default install location changed"
    } finally { $env:LOCALAPPDATA = $localRoot }

    $checks = $script:coreChecks
    $count = $script:registered.Count
    Assert-Fails { Install-HerdrKo $Tag $baseUrl $localArchive $tmp } "Refusing to replace unrelated files"
    $link = Join-Path $tmp "linked-app"
    $linkType = if ($env:OS -eq "Windows_NT") { "Junction" } else { "SymbolicLink" }
    New-Item -ItemType $linkType -Path $link -Target $dest | Out-Null
    try {
        Assert-Fails { Install-HerdrKo $Tag $baseUrl $localArchive $link } "regular installation directory"
    } finally { [IO.Directory]::Delete($link, $false) }
    $script:runningPath = Join-Path $dest "herdr-app.exe"
    $script:runningAfter = 1
    Assert-Fails { Install-HerdrKo $Tag $baseUrl $localArchive $dest } "Quit the running Herdr"
    Assert ($script:coreChecks -eq $checks) "Preflight allowed a core change"
    $script:processChecks = 0
    $script:runningAfter = 2
    Assert-Fails { Install-HerdrKo $Tag $baseUrl $localArchive $dest -SkipCore } "Quit the running Herdr"
    $script:runningPath = $null
    foreach ($bad in @{target="linux-x86_64"}, @{asset="other.tar.gz"}, @{core_min="bad"}, @{sha256="xx"}, @{commit="short"}) {
        $badDoc = $doc.Clone()
        foreach ($key in $bad.Keys) { $badDoc[$key] = $bad[$key] }
        $badDoc | ConvertTo-Json | Set-Content -LiteralPath $localManifest -Encoding UTF8
        Assert-Fails { Install-HerdrKo $Tag $ReleaseBaseUrl $localArchive $dest } "Invalid Windows release manifest"
    }
    $doc | ConvertTo-Json | Set-Content -LiteralPath $localManifest -Encoding UTF8
    [IO.File]::AppendAllText($localArchive, "tamper")
    Assert-Fails { Install-HerdrKo $Tag $ReleaseBaseUrl $localArchive $dest } "SHA-256 mismatch"
    foreach ($file in "herdr-app.exe", "LICENSE", "THIRD-PARTY-NOTICES") {
        $path = Join-Path $source $file
        $saved = [IO.File]::ReadAllBytes($path)
        [IO.File]::Delete($path)
        Write-TestArchive
        Assert-Fails { Install-HerdrKo $Tag $ReleaseBaseUrl $localArchive $dest } "Unexpected archive contents"
        [IO.File]::WriteAllBytes($path, $saved)
    }
    [IO.File]::WriteAllText((Join-Path $source "LICENSE"), "")
    Write-TestArchive
    Assert-Fails { Install-HerdrKo $Tag $ReleaseBaseUrl $localArchive $dest } "Missing or invalid herdr-app/LICENSE"
    [IO.File]::WriteAllText((Join-Path $source "LICENSE"), "LICENSE")
    Assert ($script:coreChecks -eq $checks -and $script:registered.Count -eq $count) "Invalid package changed registration or core"
    Assert ((Get-Content -LiteralPath "$dest\herdr-app.exe" -Raw) -eq "second build") "Invalid package changed installed app"
    Assert-Fails { Install-HerdrKoFiles $source $tmp } "Refusing to replace unrelated files"
    Assert (Test-Path -LiteralPath $localManifest) "Unrelated files lost"

    # A fake registry checks raw %variables%, value kinds and idempotent writes.
    $key = [pscustomobject]@{ Raw = "%USERPROFILE%\bin;C:\tools;"; Kind = [Microsoft.Win32.RegistryValueKind]::ExpandString; Writes = 0 }
    $key | Add-Member ScriptMethod GetValue {
        param($name, $default, $options)
        if ($options -ne [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames) { throw "Expanded the stored PATH" }
        return $this.Raw
    }
    $key | Add-Member ScriptMethod GetValueNames { return @("Path") }
    $key | Add-Member ScriptMethod GetValueKind { param($name) return $this.Kind }
    $key | Add-Member ScriptMethod SetValue {
        param($name, $value, $kind)
        if ($kind -ne $this.Kind) { throw "PATH value kind changed" }
        $this.Raw = $value
        $this.Writes++
    }
    Assert (Set-HerdrKoUserPath $key "C:\Herdr App") "PATH not registered"
    Assert ($key.Raw -ceq "%USERPROFILE%\bin;C:\tools;C:\Herdr App") "PATH variables or separators changed"
    Assert (!(Set-HerdrKoUserPath $key "c:\herdr app\")) "PATH entry duplicated"
    Assert (!(Set-HerdrKoUserPath $key "$env:USERPROFILE\bin")) "Expanded PATH entry duplicated"
    Assert-Fails { Set-HerdrKoUserPath $key "C:\%USERPROFILE%\Herdr" } "changes when expanded"
    $key.Kind = [Microsoft.Win32.RegistryValueKind]::String
    Assert (Set-HerdrKoUserPath $key "$env:USERPROFILE\bin") "REG_SZ must keep literal variables"
    $key.Raw = ""
    Assert (Set-HerdrKoUserPath $key "C:\App") "Empty PATH not registered"
    Assert ($key.Writes -eq 3 -and $key.Raw -ceq "C:\App") "Incorrect PATH writes"

    $quotedPath = '"C:\Apps\Herdr;Tools";C:\Tools'
    $parts = @(Split-HerdrKoPath $quotedPath)
    Assert ($parts.Count -eq 2 -and $parts[0] -ceq "C:\Apps\Herdr;Tools" -and $parts[1] -ceq "C:\Tools") "Quoted PATH parsing"
    foreach ($expand in $true, $false) {
        Assert ((Add-HerdrKoPath $quotedPath "C:\Apps\Herdr" $expand) -ceq "$quotedPath;C:\Apps\Herdr") "False PATH prefix match"
        Assert ((Add-HerdrKoPath $quotedPath "C:\Apps\Herdr;Tools" $expand) -ceq $quotedPath) "Quoted entry duplicated"
    }

    $literal = Join-Path $tmp "%USERPROFILE%\herdr-app"
    [IO.Directory]::CreateDirectory($literal) | Out-Null
    $original = Join-Path $literal "herdr-app.exe"
    [IO.File]::WriteAllText($original, "old")
    Assert-Fails { Install-HerdrKo $Tag $baseUrl $null $literal } "changes when expanded"
    Assert ($script:downloads.Count -eq $beforeLocal -and $script:coreChecks -eq $checks) "PATH preflight ran too late"
    Assert ([IO.File]::ReadAllText($original) -ceq "old") "PATH preflight replaced the previous app"
    $script:pathKind = [Microsoft.Win32.RegistryValueKind]::String
    Write-TestArchive
    Install-HerdrKo $Tag $baseUrl $localArchive $literal -SkipCore
    Assert ([IO.File]::ReadAllText($original) -ceq "second build") "REG_SZ must allow a literal installation path"
    $script:pathKind = [Microsoft.Win32.RegistryValueKind]::ExpandString

    # Registration must succeed before this install's backup or any older one is cleaned.
    $other = Join-Path $tmp "recovery\app"
    Install-HerdrKoFiles $source $other
    $old = "$other.old-$([guid]::NewGuid().ToString('N'))"
    $foreign = "$other.old-$([guid]::NewGuid().ToString('N'))"
    Copy-Item -LiteralPath $other -Destination $old -Recurse
    Copy-Item -LiteralPath $other -Destination $foreign -Recurse
    [IO.File]::WriteAllText((Join-Path $foreign "user.txt"), "keep")
    [IO.File]::WriteAllText($exe, "registration test")
    Write-TestArchive
    $script:failRegistration = $true
    Assert-Fails { Install-HerdrKo $Tag $baseUrl $localArchive $other -SkipCore } "Previous build kept at $other.old-"
    $script:failRegistration = $false
    $backups = @(Get-ChildItem -LiteralPath (Split-Path $other) -Directory -Filter "app.old-*")
    Assert ($backups.Count -eq 3) "Registration failure removed a backup"
    Assert ((Get-Content -LiteralPath "$other\herdr-app.exe" -Raw) -eq "registration test") "Partial success state changed"
    $warnings = @(Install-HerdrKo $Tag $baseUrl $localArchive $other -SkipCore 3>&1)
    Assert ("$warnings".Contains($foreign)) "Unexpected backup content was not reported"
    Assert ((Get-Content -LiteralPath "$foreign\user.txt" -Raw) -eq "keep") "Backup cleanup removed unrelated data"
    Assert ((Get-Content -LiteralPath "$foreign\herdr-app.exe" -Raw) -eq "second build") "Partially deleted foreign backup"
    Assert (@(Get-ChildItem -LiteralPath (Split-Path $other) -Directory -Filter "app.old-*").Count -eq 1) "Stale app backups remain"

    # Force failures while saving the old app, promoting the stage and rolling back.
    [IO.File]::WriteAllText($exe, "third build")
    function Rename-Item($LiteralPath, $NewName) {
        $script:moves++
        if ($script:failMoves -contains $script:moves) { throw "injected move failure $script:moves" }
        Microsoft.PowerShell.Management\Rename-Item -LiteralPath $LiteralPath -NewName $NewName
    }
    foreach ($failures in @(@(1), @(2), @(2, 3))) {
        $script:moves = 0
        $script:failMoves = $failures
        $errorText = ""
        try { Install-HerdrKoFiles $source $dest } catch { $errorText = $_.Exception.Message }
        Assert ($errorText.Contains("injected move failure")) "Failed install reported success"
        $backups = @(Get-ChildItem -LiteralPath (Split-Path $dest) -Directory -Filter "herdr-app.old-*")
        if ($failures.Count -eq 1) {
            Assert ($backups.Count -eq 0) "Successful rollback left a backup"
            Assert ((Get-Content -LiteralPath "$dest\herdr-app.exe" -Raw) -eq "second build") "Previous build lost"
        } else {
            Assert ($backups.Count -eq 1 -and $errorText.Contains($backups[0].FullName)) "Recovery path missing"
            Assert ((Get-Content -LiteralPath (Join-Path $backups[0].FullName "herdr-app.exe") -Raw) -eq "second build") "Backup lost"
        }
        Assert (!(Get-ChildItem -LiteralPath (Split-Path $dest) -Directory -Filter "herdr-app.install-*")) "Staging files remain"
    }
    Write-Host "Windows Korean installer checks passed."
} finally {
    $env:HERDR_RELEASES_URL = $originalServer
    $env:HC_VERSION = $originalVersion
    Remove-Item Function:Rename-Item -ErrorAction SilentlyContinue
    Remove-Item -LiteralPath $tmp -Recurse -Force
}
