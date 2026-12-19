# Install the whole Timbre stack on Windows x64 (PowerShell 5.1 or 7): the
# server, the desktop client and every prebuilt source plugin, then write a
# starter config:
#
#   irm https://raw.githubusercontent.com/gettimbre/timbre/main/install-full.ps1 | iex
#
# Switches, which `irm | iex` cannot pass (use the variables below, or
# & ([scriptblock]::Create((irm <url>))) -NoClient):
#   -NoClient       skip the desktop client
#   -NoPlugins      skip the source plugins
#   -NoInit         never run `timbre init`, only print the plugin blocks
#   -NoShortcut     skip the Start Menu shortcut of the client
#   -NoModifyPath   leave the user PATH as it is
#   -Music <dir>    music root for a new config
#   -Listen <addr>  listen address for a new config (default 127.0.0.1:4533)
#
# $env:TIMBRE_VERSION, $env:TIMBRE_CLIENT_VERSION, $env:TIMBRE_PROVIDERS_VERSION
#                       release tags to install (default: each repository's latest)
# $env:TIMBRE_INSTALL_DIR
#                       where the binaries go (default: $env:LOCALAPPDATA\timbre\bin)
# $env:TIMBRE_DATA_DIR  holds timbre.toml and the data directory
#                       (default: $env:LOCALAPPDATA\timbre)
# $env:TIMBRE_PLUGINS_DIR
#                       where the plugins go (default: $env:TIMBRE_DATA_DIR\plugins)
# $env:TIMBRE_MUSIC_DIR, $env:TIMBRE_LISTEN
#                       same as -Music and -Listen
# $env:TIMBRE_NO_CLIENT, $env:TIMBRE_NO_PLUGINS, $env:TIMBRE_NO_INIT,
# $env:TIMBRE_NO_SHORTCUT, $env:TIMBRE_NO_MODIFY_PATH
#                       set to 1 for the matching switch
# $env:GITHUB_TOKEN, $env:GH_TOKEN
#                       optional; sent only to api.github.com against its rate limit
#
# A new config gets self-signed TLS, an admin user `admin` and a device key
# `desktop`; an existing timbre.toml is never changed.
param(
    [switch]$NoClient,
    [switch]$NoPlugins,
    [switch]$NoInit,
    [switch]$NoShortcut,
    [switch]$NoModifyPath,
    [string]$Music = $env:TIMBRE_MUSIC_DIR,
    [string]$Listen = $env:TIMBRE_LISTEN
)

# Under `iex` an `exit` would close the caller's shell, so failures throw.
& {
    $ErrorActionPreference = 'Stop'
    # Invoke-WebRequest's progress bar slows 5.1 downloads by an order of magnitude.
    $ProgressPreference = 'SilentlyContinue'

    function Test-Flag([string]$Value) { return $Value -in @('1', 'true', 'yes') }
    $NoClient = $NoClient -or (Test-Flag $env:TIMBRE_NO_CLIENT)
    $NoPlugins = $NoPlugins -or (Test-Flag $env:TIMBRE_NO_PLUGINS)
    $NoInit = $NoInit -or (Test-Flag $env:TIMBRE_NO_INIT)
    $NoShortcut = $NoShortcut -or (Test-Flag $env:TIMBRE_NO_SHORTCUT)
    $NoModifyPath = $NoModifyPath -or (Test-Flag $env:TIMBRE_NO_MODIFY_PATH)

    if ($PSVersionTable.PSVersion.Major -lt 6) {
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    }
    if (-not [Environment]::Is64BitOperatingSystem) {
        throw 'timbre install: no prebuilt binaries for 32-bit Windows; build from source: https://github.com/gettimbre/timbre#build-from-source'
    }
    $target = 'x86_64-pc-windows-msvc'
    $token = $env:GITHUB_TOKEN
    if (-not $token) { $token = $env:GH_TOKEN }

    $dir = $env:TIMBRE_INSTALL_DIR
    if (-not $dir) { $dir = Join-Path $env:LOCALAPPDATA 'timbre\bin' }
    $data = $env:TIMBRE_DATA_DIR
    if (-not $data) { $data = Join-Path $env:LOCALAPPDATA 'timbre' }
    $pluginsDir = $env:TIMBRE_PLUGINS_DIR
    if (-not $pluginsDir) { $pluginsDir = Join-Path $data 'plugins' }
    $config = Join-Path $data 'timbre.toml'

    $tmp = Join-Path ([IO.Path]::GetTempPath()) ("timbre-install-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tmp | Out-Null

    function Resolve-LatestTag([string]$RepoSlug) {
        $headers = @{ Accept = 'application/vnd.github+json' }
        if ($token) { $headers.Authorization = "Bearer $token" }
        try {
            $tag = (Invoke-RestMethod -UseBasicParsing -Headers $headers "https://api.github.com/repos/$RepoSlug/releases/latest").tag_name
            if ($tag) { return $tag }
        } catch {
            # Fall through to the /releases/latest redirect on rate limit or API error.
        }
        try {
            $req = [System.Net.HttpWebRequest]::Create("https://github.com/$RepoSlug/releases/latest")
            $req.Method = 'HEAD'
            $req.AllowAutoRedirect = $false
            $resp = $req.GetResponse()
            $loc = $resp.Headers['Location']
            $resp.Close()
            if ($loc -match '/releases/tag/([^/?#]+)$') { return $Matches[1] }
        } catch [System.Net.WebException] {
            if ($_.Exception.Response) {
                $loc = $_.Exception.Response.Headers['Location']
                $_.Exception.Response.Close()
                if ($loc -match '/releases/tag/([^/?#]+)$') { return $Matches[1] }
            }
        }
        return $null
    }

    function Install-Binary([string]$Source, [string]$Dest) {
        $staged = "$Dest.new"
        $backup = "$Dest.old"
        Copy-Item -Force -Path $Source -Destination $staged
        if (Test-Path $backup) { Remove-Item -Force -Path $backup -ErrorAction SilentlyContinue }
        $movedOld = $false
        if (Test-Path $Dest) {
            Move-Item -Force -Path $Dest -Destination $backup
            $movedOld = $true
        }
        try {
            Move-Item -Force -Path $staged -Destination $Dest
        } catch {
            if ($movedOld -and (Test-Path $backup) -and -not (Test-Path $Dest)) {
                Move-Item -Force -Path $backup -Destination $Dest -ErrorAction SilentlyContinue
            }
            throw
        }
        Remove-Item -Force -Path $backup -ErrorAction SilentlyContinue
    }

    # Fetch <Prefix>-<tag>-<target>.zip of a repository, check it against the
    # release's SHA256SUMS.txt and return the directory it was unpacked into.
    function Get-Release([string]$Repo, [string]$Version, [string]$Prefix) {
        if ($Version -and -not $Version.StartsWith('v')) { $Version = "v$Version" }
        if (-not $Version) {
            $Version = Resolve-LatestTag $Repo
            if (-not $Version) { throw "timbre install: could not look up the latest release of $Repo" }
        }
        $work = Join-Path $tmp $Prefix
        New-Item -ItemType Directory -Path $work | Out-Null
        $archive = "$Prefix-$Version-$target.zip"
        $base = "https://github.com/$Repo/releases/download/$Version"
        Write-Host "Downloading $archive"
        $zip = Join-Path $work $archive
        $sums = Join-Path $work 'SHA256SUMS.txt'
        foreach ($file in @(@($archive, $zip), @('SHA256SUMS.txt', $sums))) {
            try {
                Invoke-WebRequest -UseBasicParsing -Uri "$base/$($file[0])" -OutFile $file[1]
            } catch {
                throw "timbre install: could not download $base/$($file[0])"
            }
        }
        $expected = $null
        foreach ($line in Get-Content $sums) {
            $fields = $line.Trim() -split '\s+'
            if ($fields.Count -ge 2 -and $fields[1].TrimStart('*') -eq $archive) { $expected = $fields[0].ToLowerInvariant() }
        }
        if (-not $expected) { throw "timbre install: $archive is not listed in SHA256SUMS.txt" }
        $actual = (Get-FileHash -Algorithm SHA256 -Path $zip).Hash.ToLowerInvariant()
        if ($actual -ne $expected) {
            throw "timbre install: SHA-256 mismatch for ${archive}: expected $expected, got $actual"
        }
        Write-Host 'SHA-256 verified'
        $unpacked = Join-Path $work 'unpacked'
        Expand-Archive -Path $zip -DestinationPath $unpacked
        return $unpacked
    }

    function Get-Sha256([string]$Path) { return (Get-FileHash -Algorithm SHA256 -Path $Path).Hash.ToLowerInvariant() }
    # A control character would end the string and start a line of its own in
    # timbre.toml. Forward slashes need no escaping and Windows accepts them.
    function ConvertTo-TomlPath([string]$Path) {
        if ($Path -match '\p{Cc}') { throw "timbre install: control characters are not allowed in a path: $Path" }
        return '"' + $Path.Replace('\', '/').Replace('"', '\"') + '"'
    }
    # Quote one argument the way the MSVC runtime splits a command line:
    # backslashes count only before a quote, so those runs are doubled.
    # Start-Process passes the line as is, and PowerShell 5.1's own quoting
    # of native arguments gets a trailing backslash or an inner quote wrong.
    function ConvertTo-NativeArgument([string]$Value) {
        if ($Value -match '\p{Cc}') { throw "timbre install: control characters are not allowed in an argument: $Value" }
        if ($Value -and $Value -notmatch '[\s"]') { return $Value }
        $escaped = [regex]::Replace($Value, '(\\*)"', { param($m) $m.Groups[1].Value * 2 + '\"' })
        $escaped = [regex]::Replace($escaped, '(\\+)$', { param($m) $m.Groups[1].Value * 2 })
        return '"' + $escaped + '"'
    }

    try {
        New-Item -ItemType Directory -Force -Path $dir | Out-Null

        $unpacked = Get-Release -Repo 'gettimbre/timbre' -Version $env:TIMBRE_VERSION -Prefix 'timbre'
        $exe = Join-Path $unpacked 'timbre.exe'
        if (-not (Test-Path $exe)) { throw 'timbre install: the server archive holds no timbre.exe' }
        $server = Join-Path $dir 'timbre.exe'
        Install-Binary $exe $server
        Write-Host "Installed $server"

        $client = $null
        if (-not $NoClient) {
            $unpacked = Get-Release -Repo 'gettimbre/timbre-client' -Version $env:TIMBRE_CLIENT_VERSION -Prefix 'timbre-desktop'
            $exe = Join-Path $unpacked 'timbre-desktop.exe'
            if (-not (Test-Path $exe)) { throw 'timbre install: the client archive holds no timbre-desktop.exe' }
            $client = Join-Path $dir 'timbre-desktop.exe'
            Install-Binary $exe $client
            Write-Host "Installed $client"
        }

        $blocks = New-Object System.Text.StringBuilder
        $pluginCount = 0
        if (-not $NoPlugins) {
            $unpacked = Get-Release -Repo 'gettimbre/timbre-providers' -Version $env:TIMBRE_PROVIDERS_VERSION -Prefix 'timbre-providers'
            New-Item -ItemType Directory -Force -Path $pluginsDir | Out-Null
            # Plugin ids come from the binaries the release ships: provider-<id>.exe.
            $binaries = @(Get-ChildItem -Recurse -File -Path $unpacked -Filter 'provider-*.exe' | Sort-Object Name)
            foreach ($binary in $binaries) {
                $id = $binary.BaseName.Substring('provider-'.Length)
                if ($id -cnotmatch '^[a-z][a-z0-9_]*$') {
                    Write-Host "Skipped $($binary.Name): not a valid plugin id"
                    continue
                }
                $dest = Join-Path $pluginsDir $binary.Name
                Install-Binary $binary.FullName $dest
                [void]$blocks.Append("`n[providers.plugins.$id]`nbinary = $(ConvertTo-TomlPath $dest)`nsha256 = `"$(Get-Sha256 $dest)`"`n")
                $pluginCount++
                Write-Host "Installed $dest"
            }
            if ($pluginCount -eq 0) { throw 'timbre install: the plugin archive holds no provider-*.exe binaries' }
        }

        $key = $null
        if (Test-Path $config) {
            if ($pluginCount) {
                & $server --config $config plugin sync --dir $pluginsDir | Out-Null
                if ($LASTEXITCODE -eq 0) {
                    & $server --config $config plugin verify | Out-Null
                    if ($LASTEXITCODE -ne 0) {
                        throw "timbre install: updated plugin pins in $config failed verification"
                    }
                    Write-Host "Updated plugin SHA-256 pins in $config (comments and existing settings preserved)"
                } else {
                    Write-Host "`n$config exists. Run this command to refresh plugin pins and restart the server:"
                    Write-Host "  & `"$server`" --config `"$config`" plugin sync --dir `"$pluginsDir`""
                }
            }
        } elseif ($NoInit) {
            if ($pluginCount) {
                Write-Host "`nNo config was written. Add these blocks to your timbre.toml:"
                Write-Host $blocks.ToString()
            }
        } else {
            New-Item -ItemType Directory -Force -Path $data | Out-Null
            $initArgs = @('init', '--output', $config, '--data-dir', (Join-Path $data 'data'), '--tls', 'self-signed', '--admin', 'admin', '--device', 'desktop')
            if ($Listen) { $initArgs += @('--listen', $Listen) }
            if ($Music) { $initArgs += @('--music', $Music) }
            $outFile = Join-Path $tmp 'init.out'
            $errFile = Join-Path $tmp 'init.err'
            $inFile = Join-Path $tmp 'init.in'
            New-Item -ItemType File -Path $inFile | Out-Null
            # Start-Process keeps init's stderr log from turning into an error
            # record on 5.1; it joins arguments without quoting them.
            $argLine = ($initArgs | ForEach-Object { ConvertTo-NativeArgument $_ }) -join ' '
            $proc = Start-Process -FilePath $server -ArgumentList $argLine -NoNewWindow -Wait -PassThru `
                -RedirectStandardInput $inFile -RedirectStandardOutput $outFile -RedirectStandardError $errFile
            if ($proc.ExitCode -ne 0) {
                Get-Content $errFile, $outFile | Write-Host
                throw "timbre install: timbre init failed with exit code $($proc.ExitCode)"
            }
            # `device issue` prints the key on its own line before init's summary.
            foreach ($line in Get-Content $outFile) {
                if ($line.StartsWith('Wrote ')) { Write-Host $line; break }
                if ($line -match '^[A-Za-z0-9_-]{20,}$') { $key = $line }
            }
            if ($pluginCount) {
                & $server --config $config plugin sync --dir $pluginsDir | Out-Null
                if ($LASTEXITCODE -eq 0) {
                    & $server --config $config plugin verify | Out-Null
                    if ($LASTEXITCODE -ne 0) {
                        if ($key) { Write-Host "Device key (save this): $key" }
                        throw "timbre install: generated plugin configuration failed verification"
                    }
                    Write-Host "Synced $pluginCount plugin(s) into $config"
                } else {
                    [IO.File]::AppendAllText($config, $blocks.ToString())
                    Write-Host "Added $pluginCount plugin blocks to $config"
                }
            }
        }
    } finally {
        Remove-Item -Recurse -Force -Path $tmp -ErrorAction SilentlyContinue
    }

    if ($NoModifyPath) {
        Write-Host 'Left the user PATH as it is'
    } else {
        # Read and write the raw registry value: going through
        # [Environment]::SetEnvironmentVariable stores it as REG_SZ and freezes
        # entries like %USERPROFILE%\bin.
        $regKey = Get-Item -Path 'HKCU:\Environment'
        $userPath = [string]$regKey.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
        $entries = @($userPath -split ';' | Where-Object { $_ } | ForEach-Object { [Environment]::ExpandEnvironmentVariables($_).TrimEnd('\') })
        if ($entries -contains $dir.TrimEnd('\')) {
            Write-Host "$dir is already on the user PATH"
        } else {
            $newPath = if ($userPath.TrimEnd(';')) { $userPath.TrimEnd(';') + ';' + $dir } else { $dir }
            Set-ItemProperty -Path 'HKCU:\Environment' -Name 'Path' -Value $newPath -Type ExpandString
            # Tell running programs the environment changed, so new terminals see it.
            if (-not ('TimbreInstall.Env' -as [type])) {
                Add-Type -Namespace TimbreInstall -Name Env -MemberDefinition @'
[DllImport("user32.dll", SetLastError = true, CharSet = CharSet.Unicode)]
public static extern IntPtr SendMessageTimeout(IntPtr hWnd, uint Msg, UIntPtr wParam, string lParam, uint fuFlags, uint uTimeout, out UIntPtr lpdwResult);
'@
            }
            $result = [UIntPtr]::Zero
            [void][TimbreInstall.Env]::SendMessageTimeout([IntPtr]0xffff, 0x1A, [UIntPtr]::Zero, 'Environment', 2, 5000, [ref]$result)
            $env:Path = "$env:Path;$dir"
            Write-Host "Added $dir to the user PATH; terminals opened from now on will find timbre"
        }
    }

    if ($client -and $NoShortcut) {
        Write-Host 'Skipped the Start Menu shortcut'
    } elseif ($client) {
        # The binary is already in place, so a broken shortcut only warns.
        try {
            $programs = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs'
            New-Item -ItemType Directory -Force -Path $programs | Out-Null
            $lnkPath = Join-Path $programs 'Timbre.lnk'
            $shell = New-Object -ComObject WScript.Shell
            $lnk = $shell.CreateShortcut($lnkPath)
            $lnk.TargetPath = $client
            $lnk.WorkingDirectory = $dir
            $lnk.IconLocation = "$client,0"
            $lnk.Description = 'Timbre'
            $lnk.Save()
            [void][Runtime.InteropServices.Marshal]::ReleaseComObject($shell)
            Write-Host "Added the Start Menu shortcut $lnkPath"
        } catch {
            Write-Warning "timbre install: could not create the Start Menu shortcut ($_)"
        }
    }

    if (-not (Test-Path $config)) {
        Write-Host "`nStart the server: & `"$server`" init, then & `"$server`" --config <path> serve"
        Write-Host 'Connect timbre-desktop with the address and device key init prints'
        return
    }

    $address = $null
    $scheme = 'http'
    $inTls = $false
    foreach ($line in Get-Content $config) {
        if ($line -match '^\[') { $inTls = ($line -match '^\[tls\]') }
        if (-not $address -and $line -match '^listen\s*=\s*\[\s*"([^"]*)"') { $address = $Matches[1] }
        if ($inTls -and $line -match '^enabled\s*=\s*true') { $scheme = 'https' }
    }
    if ($address -like '0.0.0.0:*') { $address = '127.0.0.1:' + $address.Substring(8) }
    if ($address -like '`[::`]:*') { $address = '[::1]:' + $address.Substring(5) }
    Write-Host "`nStart the server: & `"$server`" --config `"$config`" serve"
    if ($key) {
        Write-Host "Connect timbre-desktop to ${scheme}://$address with the device key $key"
    } else {
        Write-Host "Connect timbre-desktop to ${scheme}://$address with a device key from: & `"$server`" --config `"$config`" device issue <user> desktop"
    }
}
