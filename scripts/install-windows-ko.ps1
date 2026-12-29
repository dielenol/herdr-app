# Install the Windows x64 Korean build for the current user. No admin needed.
# -ReleaseBaseUrl is the parent of the tag directory. For offline app installs,
# keep ko-win-manifest.json beside -ArchivePath and use -SkipCore if needed.
param(
    [string]$Tag = "ko-win-latest",
    [string]$ReleaseBaseUrl = "https://github.com/dielenol/herdr-app/releases/download",
    [string]$ArchivePath,
    [string]$InstallDir,
    [switch]$SkipCore
)

function Get-HerdrKoHash($File) {
    $hash = [Security.Cryptography.SHA256]::Create()
    try {
        $stream = [IO.File]::OpenRead($File)
        try {
            return [BitConverter]::ToString($hash.ComputeHash($stream)).Replace("-", "").ToLowerInvariant()
        } finally { $stream.Dispose() }
    } finally { $hash.Dispose() }
}

function Get-HerdrKoFiles {
    "herdr-app.exe", "herdr-app.svg", "LICENSE", "THIRD-PARTY-NOTICES"
}

function Enable-HerdrKoTls {
    if ($PSVersionTable.PSEdition -eq "Desktop") {
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    }
}

function Test-HerdrKoTag($Name) {
    return $Name -is [string] -and $Name -cmatch '\Ako-win-[a-zA-Z0-9][a-zA-Z0-9._-]{0,99}\z' -and $Name -cnotmatch '\.\.|\.lock$|\.$'
}

function Expand-HerdrKoArchive($Archive, $Work) {
    # Git Bash's tar treats a Windows drive letter as a remote host.
    $tar = Join-Path $env:SystemRoot "System32\tar.exe"
    if (-not (Test-Path -LiteralPath $tar -PathType Leaf)) { throw "Windows tar.exe is required." }
    $expected = @(Get-HerdrKoFiles | ForEach-Object { "herdr-app/$_" })
    $entries = @(& $tar -tzf $Archive)
    if ($LASTEXITCODE) { throw "Cannot list archive." }
    $files = @($entries | Where-Object { $_ -cne "herdr-app/" })
    if ($files.Count -ne $expected.Count -or (Compare-Object $expected $files -CaseSensitive)) {
        throw "Unexpected archive contents."
    }
    $types = @(& $tar -tvzf $Archive)
    if ($LASTEXITCODE -or $types.Count -ne $entries.Count -or (@($types -cnotmatch '^[-d]').Count -gt 0)) {
        throw "Archive must contain only regular files and directories."
    }
    & $tar -xzf $Archive -C $Work
    if ($LASTEXITCODE) { throw "Cannot extract the app." }
    foreach ($name in $expected) {
        $item = Get-Item -LiteralPath (Join-Path $Work $name) -Force -ErrorAction Stop
        if ($item.PSIsContainer -or !$item.Length -or ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Missing or invalid $name."
        }
    }
}

function Get-HerdrKoPackage($Work, $Tag, $ReleaseBaseUrl, $ArchivePath) {
    $ErrorActionPreference = "Stop"
    $asset = "herdr-app-ko-windows-x86_64.tar.gz"
    $archive = Join-Path $Work $asset
    $manifest = Join-Path $Work "ko-win-manifest.json"
    if ($ArchivePath) {
        $local = Get-Item -LiteralPath $ArchivePath -Force
        if ($local.PSIsContainer) { throw "ArchivePath must be a file." }
        $manifest = Join-Path $local.DirectoryName "ko-win-manifest.json"
    } else {
        if (!(Test-HerdrKoTag $Tag)) { throw "Invalid ko-win tag." }
        $base = $ReleaseBaseUrl.TrimEnd('/')
        if (([uri]$base).Scheme -ne "https") { throw "The release URL must use HTTPS." }
        Enable-HerdrKoTls
        try {
            Invoke-WebRequest -UseBasicParsing -Uri "$base/$Tag/ko-win-manifest.json" -OutFile $manifest
        } catch {
            # Only a missing rolling manifest can mean a rotation is in progress.
            $response = $_.Exception.PSObject.Properties["Response"]
            if ($Tag -cne "ko-win-latest" -or !$response -or !$response.Value -or
                !$response.Value.PSObject.Properties["StatusCode"] -or [int]$response.Value.StatusCode -ne 404) { throw }
            Invoke-WebRequest -UseBasicParsing -Uri "$base/$Tag/previous-ko-win-manifest.json" -OutFile $manifest
        }
    }

    $m = Get-Content -LiteralPath $manifest -Raw -Encoding UTF8 | ConvertFrom-Json
    foreach ($key in "version", "commit", "core_min", "target", "asset", "sha256", "url") {
        if ($m.$key -isnot [string] -or !$m.$key) { throw "Invalid manifest field: $key." }
    }
    if ($m.target -cne "windows-x86_64" -or $m.asset -cne $asset -or
        $m.sha256 -notmatch '\A[0-9a-f]{64}\z' -or $m.commit -notmatch '\A[0-9a-f]{40}\z' -or
        $m.core_min -notmatch '\A[0-9]+\.[0-9]+\.[0-9]+\z') { throw "Invalid Windows release manifest." }
    $release = $m.PSObject.Properties["release_tag"]
    if ($release -and (!(Test-HerdrKoTag $release.Value) -or $release.Value -eq "ko-win-latest")) {
        throw "Invalid immutable release_tag."
    }
    if ($ArchivePath) {
        # Hash and extract the same private copy, even if the original changes.
        Copy-Item -LiteralPath $local.FullName -Destination $archive
    } else {
        # Only the rolling bootstrap follows a pointer. Pinned downloads stay on the exact requested tag.
        if ($Tag -ceq "ko-win-latest") {
            if (!$release) { throw "Missing immutable release_tag." }
            $Tag = $release.Value
        } elseif ($release -and $release.Value -cne $Tag) {
            throw "Manifest release_tag does not match the requested tag."
        }
        Invoke-WebRequest -UseBasicParsing -Uri "$base/$Tag/$asset" -OutFile $archive
    }
    if ((Get-HerdrKoHash $archive) -ne $m.sha256) { throw "Archive SHA-256 mismatch." }
    Expand-HerdrKoArchive $archive $Work
    return $m
}

function Invoke-HerdrKoCoreVersion($Binary) {
    $ErrorActionPreference = "Continue" # Windows PowerShell 5.1 treats redirected stderr as an error.
    $text = & $Binary --version 2>$null
    if ($LASTEXITCODE -eq 0) { return $text }
}

function Split-HerdrKoPath([string]$Raw) {
    # Windows split_paths removes quotes and only splits on unquoted semicolons.
    $start = 0
    $valid = $true
    for ($i = 0; $i -le $Raw.Length; $i++) {
        if ($i -eq $Raw.Length -or $Raw[$i] -eq ';') {
            if ($valid) { $Raw.Substring($start, $i - $start).Trim().Replace('"', '') }
            $start = $i + 1
            $valid = $true
        } elseif ($Raw[$i] -eq '"') {
            $end = $Raw.IndexOf('"', $i + 1)
            if ($end -lt 0) { $valid = $false } # Ignore the malformed entry, not the rest of PATH.
            else { $i = $end }
        }
    }
}

function Get-HerdrKoCoreVersion {
    # Match mods::app_dir and core_bin::find_host. HC_INSTALL_DIR alone isn't a search path.
    $config = if ($env:HERDR_APP_HOME) { $env:HERDR_APP_HOME }
              elseif ($env:XDG_CONFIG_HOME) { Join-Path $env:XDG_CONFIG_HOME "herdr-app" }
              else { Join-Path $env:USERPROFILE ".config\herdr-app" }
    $configured = $null
    try {
        $path = Join-Path $config "settings.json"
        if ([IO.File]::Exists($path)) {
            $configured = (Get-Content -LiteralPath $path -Raw -Encoding UTF8 | ConvertFrom-Json -ErrorAction Stop).core
            if ($configured -isnot [string]) { $configured = $null }
            elseif ($configured.StartsWith("~/")) { $configured = Join-Path $env:USERPROFILE $configured.Substring(2) }
        }
    } catch { $configured = $null }
    $dirs = @(Split-HerdrKoPath $env:Path) + @((Join-Path $env:LOCALAPPDATA "Programs\herdr-core"), (Join-Path $env:USERPROFILE ".cargo\bin"))
    $candidates = @($configured)
    foreach ($dir in $dirs) {
        try {
            if (![IO.Path]::IsPathRooted($dir)) { continue }
            foreach ($name in "herdr-core.exe", "hc.exe") {
                $candidates += [IO.Path]::Combine($dir, $name)
            }
        } catch { continue } # .NET Framework rejects malformed PATH entries.
    }
    foreach ($bin in $candidates) {
        try {
            if (!$bin -or ![IO.File]::Exists($bin)) { continue }
            $text = Invoke-HerdrKoCoreVersion $bin
            if ("$text".Trim() -cmatch '\Ahc ([0-9]+\.[0-9]+\.[0-9]+)(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?\z') {
                return [version]$Matches[1]
            }
        } catch { continue }
    }
}

function Install-HerdrKoCore {
    # Use only the official core channel. Preserve the caller's environment.
    $previous = $env:HERDR_RELEASES_URL
    try {
        $env:HERDR_RELEASES_URL = $null
        Enable-HerdrKoTls
        $installer = Invoke-RestMethod -UseBasicParsing -Uri "https://releases.herdr.dev/core/install.ps1"
        & ([scriptblock]::Create($installer))
    } finally { $env:HERDR_RELEASES_URL = $previous }
}

function Confirm-HerdrKoCore([version]$Minimum) {
    $have = Get-HerdrKoCoreVersion
    if ($have -and $have -ge $Minimum) { return }
    try {
        if ($env:HC_VERSION -match '\Av?([0-9]+\.[0-9]+\.[0-9]+)(?:[-+].*)?\z' -and [version]$Matches[1] -lt $Minimum) {
            throw "HC_VERSION pins $env:HC_VERSION below $Minimum. Update or unset HC_VERSION."
        }
        Install-HerdrKoCore
        $have = Get-HerdrKoCoreVersion
        if (!$have -or $have -lt $Minimum) {
            throw "Herdr needs hc $Minimum or newer. Check settings.json core and PATH."
        }
    } catch {
        throw "Core installation failed. $_ WSL-only users can rerun with -SkipCore."
    }
}

function Test-HerdrKoRunning($Directory) {
    $exe = Join-Path $Directory "herdr-app.exe"
    foreach ($process in Get-Process -Name herdr-app -ErrorAction SilentlyContinue) {
        if (!$process.Path) { throw "Cannot verify a running Herdr process. Quit Herdr and retry." }
        if ($process.Path -ieq $exe) { return $true }
    }
    return $false
}

function Assert-HerdrKoDirectory($Destination) {
    $files = Get-HerdrKoFiles
    if (Test-Path -LiteralPath $Destination) {
        $old = Get-Item -LiteralPath $Destination -Force
        if (!$old.PSIsContainer -or ($old.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            throw "Expected a regular installation directory: $Destination"
        }
        $items = @(Get-ChildItem -LiteralPath $Destination -Force)
        if ($items.Count -and ($items.Name -notcontains "herdr-app.exe" -or
            ($items | Where-Object { $_.Name -notin $files -or $_.PSIsContainer -or ($_.Attributes -band [IO.FileAttributes]::ReparsePoint) }))) {
            throw "Refusing to replace unrelated files in $Destination"
        }
    }
    if (Test-HerdrKoRunning $Destination) { throw "Quit the running Herdr at $Destination before installing." }
}

function Remove-HerdrKoBackups($Destination) {
    $parent = [IO.Path]::GetDirectoryName($Destination)
    $pattern = "\A$([regex]::Escape([IO.Path]::GetFileName($Destination)))\.old-[0-9a-f]{32}\z"
    foreach ($folder in Get-ChildItem -LiteralPath $parent -Directory -Force) {
        if ($folder.Name -notmatch $pattern) { continue }
        $backup = $folder.FullName
        try {
            # Check the whole backup before touching any file. Never follow a directory or junction.
            Assert-HerdrKoDirectory $backup
            foreach ($name in Get-HerdrKoFiles) {
                [IO.File]::Delete((Join-Path $backup $name))
            }
            if (Get-ChildItem -LiteralPath $backup -Force) { throw "Backup is not empty." }
            [IO.Directory]::Delete($backup, $false)
        } catch {
            Write-Warning "Backup remains at $backup. Inspect it before removing anything. $_"
        }
    }
}

function Install-HerdrKoFiles($Source, $Destination) {
    $ErrorActionPreference = "Stop"
    $stage = "$Destination.install-$([guid]::NewGuid().ToString('N'))"
    $backup = "$Destination.old-$([guid]::NewGuid().ToString('N'))"
    try {
        [IO.Directory]::CreateDirectory($stage) | Out-Null
        foreach ($name in Get-HerdrKoFiles) {
            Copy-Item -LiteralPath (Join-Path $Source $name) -Destination $stage
        }
        Assert-HerdrKoDirectory $Destination
        if (Test-Path -LiteralPath $Destination) {
            Rename-Item -LiteralPath $Destination -NewName ([IO.Path]::GetFileName($backup))
        }
        try {
            Rename-Item -LiteralPath $stage -NewName ([IO.Path]::GetFileName($Destination))
        } catch {
            $installError = $_
            if (Test-Path -LiteralPath $backup) {
                try {
                    Rename-Item -LiteralPath $backup -NewName ([IO.Path]::GetFileName($Destination))
                } catch {
                    throw "Installation failed: $installError. Could not restore the previous build at ${backup}: $_"
                }
            }
            throw $installError
        }
        if (Test-Path -LiteralPath $backup) { return $backup }
    } finally {
        if (Test-Path -LiteralPath $stage) { Remove-Item -LiteralPath $stage -Recurse -Force }
    }
}

function Get-HerdrKoPathKind($Key) {
    if ($Key -and $Key.GetValueNames() -contains "Path") { return $Key.GetValueKind("Path") }
    return [Microsoft.Win32.RegistryValueKind]::ExpandString
}

function Get-HerdrKoUserPathKind {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment")
    try { Get-HerdrKoPathKind $key }
    finally { if ($key) { $key.Close() } }
}

function Assert-HerdrKoPathExpansion($Directory, $Expand) {
    if ([Environment]::ExpandEnvironmentVariables($Directory) -cne $Directory) {
        if ($null -eq $Expand) {
            $Expand = (Get-HerdrKoUserPathKind) -eq [Microsoft.Win32.RegistryValueKind]::ExpandString
        }
        if ($Expand) { throw "The installation directory changes when expanded in PATH. Choose another -InstallDir." }
    }
}

function Add-HerdrKoPath([string]$Raw, $Directory, [bool]$Expand = $false) {
    Assert-HerdrKoPathExpansion $Directory $Expand
    foreach ($value in Split-HerdrKoPath $Raw) {
        if ($Expand) { $value = [Environment]::ExpandEnvironmentVariables($value) }
        if ($value.TrimEnd("\") -ieq $Directory.TrimEnd("\")) { return $Raw }
    }
    if ($Raw) { return "$($Raw.TrimEnd(';'));$Directory" }
    return $Directory
}

function Set-HerdrKoUserPath($Key, $Directory) {
    $raw = [string]$Key.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
    $kind = Get-HerdrKoPathKind $Key
    $new = Add-HerdrKoPath $raw $Directory ($kind -eq [Microsoft.Win32.RegistryValueKind]::ExpandString)
    if ($new -ceq $raw) { return $false }
    $Key.SetValue("Path", $new, $kind)
    return $true
}

function Register-HerdrKoApp($Directory) {
    $menu = Join-Path ([Environment]::GetFolderPath("Programs")) "Herdr.lnk"
    $link = (New-Object -ComObject WScript.Shell).CreateShortcut($menu)
    $link.TargetPath = Join-Path $Directory "herdr-app.exe"
    $link.WorkingDirectory = $env:USERPROFILE
    $link.Description = "Terminals and coding agents that keep running"
    $link.Save()

    $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("Environment")
    try { $changed = Set-HerdrKoUserPath $key $Directory }
    finally { $key.Close() }
    if ($changed) {
        # Notify other programs without rewriting the raw PATH via .NET.
        $notify = "HERDR_INSTALLING_$PID"
        [Environment]::SetEnvironmentVariable($notify, "1", "User")
        [Environment]::SetEnvironmentVariable($notify, $null, "User")
    }
    $env:Path = Add-HerdrKoPath $env:Path $Directory
}

function Install-HerdrKo($Tag, $ReleaseBaseUrl, $ArchivePath, $InstallDir, [switch]$SkipCore) {
    $ErrorActionPreference = "Stop"
    $ProgressPreference = "SilentlyContinue"
    if (!$InstallDir) { $InstallDir = Join-Path $env:LOCALAPPDATA "Programs\herdr-app" }
    $dir = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($InstallDir).TrimEnd("\", "/")
    if (!$dir -or $dir -match '[;]|:$') { throw "Invalid installation directory." }
    Assert-HerdrKoPathExpansion $dir
    Assert-HerdrKoDirectory $dir
    $work = Join-Path ([IO.Path]::GetTempPath()) "herdr-ko-$([guid]::NewGuid().ToString('N'))"
    New-Item -ItemType Directory -Path $work | Out-Null
    try {
        $manifest = Get-HerdrKoPackage $work $Tag $ReleaseBaseUrl $ArchivePath
        if (!$SkipCore) { Confirm-HerdrKoCore $manifest.core_min }
        $backup = Install-HerdrKoFiles (Join-Path $work "herdr-app") $dir
        try {
            Register-HerdrKoApp $dir
        } catch {
            $recovery = if ($backup) { " Previous build kept at $backup. To restore it, quit Herdr, move $dir aside, and rename that backup to $dir." }
            throw "App files installed at $dir, but Start menu or PATH registration failed. $_ Rerun install-windows-ko.ps1 to repair registration.$recovery"
        }
        Remove-HerdrKoBackups $dir
        Write-Host "Installed Herdr Korean $($manifest.version) at $dir. Windows SmartScreen may warn about this unsigned build."
        Write-Host "To update manually, quit Herdr and rerun install-windows-ko.ps1. Run 'hc update' to update the core."
    } finally {
        Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
    }
}

# Dot-sourcing only loads functions, with no download, registry or app changes.
if ($MyInvocation.InvocationName -eq '.') { return }
if ($env:OS -ne "Windows_NT") { throw "This installer requires Windows." }
$arch = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
if ($arch -ne "AMD64") { throw "This build requires Windows x64." }
Install-HerdrKo $Tag $ReleaseBaseUrl $ArchivePath $InstallDir -SkipCore:$SkipCore
