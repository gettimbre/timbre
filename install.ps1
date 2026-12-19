# Install a prebuilt Timbre binary on Windows x64 (PowerShell 5.1 or 7):
#
#   irm https://raw.githubusercontent.com/gettimbre/timbre/main/install.ps1 | iex
#
# $env:TIMBRE_VERSION   release tag to install (default: the latest release)
# $env:TIMBRE_BASE_URL  a directory holding the archives and SHA256SUMS.txt, used
#                       instead of the release downloads; for testing this script
#                       against a local copy
#
# The binary goes to $env:LOCALAPPDATA\timbre\bin, which is added to the user
# PATH when it is not there yet.

# Under `iex` an `exit` would close the caller's shell, so failures throw.
& {
    $ErrorActionPreference = 'Stop'
    # Invoke-WebRequest's progress bar slows 5.1 downloads by an order of magnitude.
    $ProgressPreference = 'SilentlyContinue'
    $repo = 'gettimbre/timbre'

    if ($PSVersionTable.PSVersion.Major -lt 6) {
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    }
    if (-not [Environment]::Is64BitOperatingSystem) {
        throw "timbre install: no prebuilt binary for 32-bit Windows; build from source: https://github.com/$repo#build-from-source"
    }
    $target = 'x86_64-pc-windows-msvc'

    $token = $env:GITHUB_TOKEN
    if (-not $token) { $token = $env:GH_TOKEN }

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

    $version = $env:TIMBRE_VERSION
    if ($version -and -not $version.StartsWith('v')) { $version = "v$version" }
    if (-not $version) {
        $version = Resolve-LatestTag $repo
        if (-not $version) {
            throw "timbre install: could not look up the latest release; set `$env:TIMBRE_VERSION = 'vX.Y.Z'"
        }
    }

    $archive = "timbre-$version-$target.zip"
    $base = $env:TIMBRE_BASE_URL
    if (-not $base) { $base = "https://github.com/$repo/releases/download/$version" }
    $tmp = Join-Path ([IO.Path]::GetTempPath()) ("timbre-install-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $tmp | Out-Null
    try {
        Write-Host "Downloading $archive"
        $zip = Join-Path $tmp $archive
        $sums = Join-Path $tmp 'SHA256SUMS.txt'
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

        $unpacked = Join-Path $tmp 'unpacked'
        Expand-Archive -Path $zip -DestinationPath $unpacked
        $exe = Join-Path $unpacked 'timbre.exe'
        if (-not (Test-Path $exe)) { throw 'timbre install: the archive holds no timbre.exe' }

        $dir = Join-Path $env:LOCALAPPDATA 'timbre\bin'
        New-Item -ItemType Directory -Force -Path $dir | Out-Null
        Install-Binary $exe (Join-Path $dir 'timbre.exe')
        Write-Host "Installed $(Join-Path $dir 'timbre.exe')"
    } finally {
        Remove-Item -Recurse -Force -Path $tmp -ErrorAction SilentlyContinue
    }

    # Read and write the raw registry value: going through
    # [Environment]::SetEnvironmentVariable stores it as REG_SZ and freezes
    # entries like %USERPROFILE%\bin.
    $key = Get-Item -Path 'HKCU:\Environment'
    $userPath = [string]$key.GetValue('Path', '', 'DoNotExpandEnvironmentNames')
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

    & (Join-Path $dir 'timbre.exe') --version
}
