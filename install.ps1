<#
.SYNOPSIS
    Phira-mp+ Windows installer and lifecycle manager.

.DESCRIPTION
    Installs, upgrades, rolls back, diagnoses and uninstalls the Phira-mp+
    daemon (pmpd), client (pmp) and admin tool (pmp-admin) on Windows.

    Release assets are downloaded from GitHub Releases over HTTPS and verified
    against SHA256SUMS before anything on the host is changed. A fresh install
    writes server_config.yml, registers a Windows service named pmpd (unless
    -UserMode or -NoService), starts it and waits for /health/live and
    /health/ready before reporting success.

    Commands are positional (default: install):
        install, upgrade, rollback, uninstall, doctor, version

    Database note: pmpd defaults to the embedded PostgreSQL subprocess when no
    external database_url is configured. This installer currently still
    requires/provisions an external PostgreSQL URL (-DbUrl/-DbUrlFile) for
    fresh installs and preserves it on upgrade; switching the installer
    default to embedded (install PostgreSQL server binaries only and write an
    embedded config, without creating a system role/database) is planned for a
    follow-up release.

.PARAMETER Version
    Release tag to install, for example v2.0.0. Default: latest (resolved from
    https://api.github.com/repos/HyperSynapseNetwork/Phira-mp-plus/releases/latest).

.PARAMETER BaseUrl
    Release download base URL. Default:
    https://github.com/HyperSynapseNetwork/Phira-mp-plus/releases/download
    Must be https.

.PARAMETER LocalBinary
    Path to a local pmpd.exe. Skips downloading the daemon asset.

.PARAMETER LocalClient
    Path to a local pmp.exe. Skips downloading the client asset.

.PARAMETER LocalAdmin
    Path to a local pmp-admin.exe. Skips downloading the admin tool asset.

.PARAMETER Prefix
    Binaries root. Binaries are placed in Prefix\bin. Default:
    %ProgramFiles%\pmpd (or %LOCALAPPDATA%\Programs\pmpd with -UserMode).

.PARAMETER DataDir
    Config and data root: server_config.yml, data\, plugins\, log\, backups\.
    Default: %ProgramData%\pmpd (or %LOCALAPPDATA%\pmpd with -UserMode).

.PARAMETER DbUrl
    PostgreSQL URL (postgres://...). Required for a fresh install or when
    -ForceConfig rewrites server_config.yml. When an existing config is kept,
    the database_url already in that config is used.

.PARAMETER DbUrlFile
    File whose first non-empty line is the PostgreSQL URL. Used when -DbUrl is
    not provided. The file contents are never printed.

.PARAMETER Port
    Game TCP port. Default: 12346.

.PARAMETER HttpPort
    HTTP health/API port. Default: 12347.

.PARAMETER HttpBind
    HTTP bind address. Default: 127.0.0.1.

.PARAMETER ServerName
    Server display name written to server_config.yml. Default: Phira-mp+.

.PARAMETER AdminIds
    Comma-separated list of admin Phira IDs, for example "1,2,3".

.PARAMETER ServiceName
    Windows service name. Default: pmpd.

.PARAMETER ServiceAccount
    Service logon account. Default: LocalSystem. LocalSystem, LocalService and
    NetworkService are configured directly; other accounts are set as the
    service logon account and must already be able to log on as a service
    (for example a group managed service account).

.PARAMETER UserMode
    Per-user install under %LOCALAPPDATA%: no service, no health gate, no
    machine PMP_SOCKET and no administrator requirement.

.PARAMETER NoService
    Install files and config without registering or starting a service.

.PARAMETER NoModifyPath
    Do not add the binaries directory to the user PATH (and, on uninstall, do
    not remove it).

.PARAMETER ForceConfig
    Replace an existing server_config.yml. A timestamped copy of the previous
    file is written under DataDir\backups.

.PARAMETER Purge
    With uninstall, also delete DataDir (config, data, plugins, log, backups).

.PARAMETER NonInteractive
    Never prompt. Destructive actions that require confirmation must pass -Yes.

.PARAMETER Yes
    Confirm destructive actions (required for -Purge in non-interactive mode).

.PARAMETER SelfTest
    Run the offline self-test. No network, no service changes, no administrator
    privileges. Exits 0 and prints "install.ps1 self-test: ok" on success.

.PARAMETER DryRun
    Print planned actions without downloading, writing or changing anything.

.PARAMETER Help
    Show the usage text. Aliases: -h, -?, --help.

.EXAMPLE
    powershell -NoProfile -ExecutionPolicy Bypass -File .\install.ps1 install -Version v2.0.0 -DbUrl 'postgres://pmp:pmp@127.0.0.1:5432/phira_mp_plus' -NonInteractive

.EXAMPLE
    .\install.ps1 doctor

.EXAMPLE
    .\install.ps1 upgrade -Version latest -NonInteractive

.EXAMPLE
    .\install.ps1 uninstall -Purge -Yes -NonInteractive

.EXAMPLE
    .\install.ps1 -SelfTest

.NOTES
    Exit codes: 0 success, 1 unexpected error or self-test failure, 2 usage,
    4 download/checksum, 5 database/config, 6 config write, 7 service/install,
    8 health.
#>

Set-StrictMode -Version 2.0
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

# ---- constants ---------------------------------------------------------

$script:Repo = 'HyperSynapseNetwork/Phira-mp-plus'
$script:DefaultBaseUrl = 'https://github.com/HyperSynapseNetwork/Phira-mp-plus/releases/download'
$script:ApiLatest = 'https://api.github.com/repos/HyperSynapseNetwork/Phira-mp-plus/releases/latest'
$script:DefaultGamePort = 12346
$script:DefaultHttpPort = 12347
$script:DefaultHttpBind = '127.0.0.1'
$script:HealthTimeoutSec = 90
$script:ServiceDisplayName = 'Phira-mp+ Server'
$script:ServiceDescription = 'Phira-mp+ headless game server (OpenUDS control plane, HTTP health endpoints)'
$script:ValidCommands = @('install', 'upgrade', 'rollback', 'uninstall', 'doctor', 'version')
$script:AssetDaemon = 'pmpd-windows-x86_64'
$script:AssetClient = 'pmp-windows-x86_64.exe'
$script:AssetAdmin = 'pmp-admin-windows-x86_64.exe'
$script:AssetSums = 'SHA256SUMS'
$script:AssetInstaller = 'install.ps1'

# ---- output and failures ----------------------------------------------

function Write-Info {
    param([string]$Message)
    Write-Host $Message
}

function Write-Warn {
    param([string]$Message)
    [Console]::Error.WriteLine('warning: ' + $Message)
}

function Write-Err {
    param([string]$Message)
    [Console]::Error.WriteLine('error: ' + $Message)
}

function New-FailureException {
    param([int]$Code, [string]$Message, [bool]$ShowUsage)
    $ex = New-Object System.Exception -ArgumentList $Message
    $ex.Data['PmpExitCode'] = $Code
    $ex.Data['PmpShowUsage'] = $ShowUsage
    return $ex
}

function Fail {
    param([int]$Code, [string]$Message, [switch]$ShowUsage)
    throw (New-FailureException -Code $Code -Message $Message -ShowUsage ([bool]$ShowUsage))
}

function Get-FailureInfo {
    param($Exception)
    $probe = $Exception
    while ($null -ne $probe) {
        if ($probe.Data -and $probe.Data.Contains('PmpExitCode')) {
            return [pscustomobject]@{
                IsFailure = $true
                Code      = [int]$probe.Data['PmpExitCode']
                Message   = [string]$probe.Message
                ShowUsage = [bool]$probe.Data['PmpShowUsage']
            }
        }
        $probe = $probe.InnerException
    }
    $message = 'unknown error'
    if ($null -ne $Exception) { $message = [string]$Exception.Message }
    return [pscustomobject]@{
        IsFailure = $false
        Code      = 1
        Message   = $message
        ShowUsage = $false
    }
}

function Show-Usage {
    $usage = @'
Phira-mp+ Windows installer and lifecycle manager.

Usage:
  install.ps1 [command] [options]

Commands (default: install):
  install      Install binaries, config and the Windows service; verify health.
  upgrade      Download and verify a new version, back up current binaries to
               *.bak, restart, and restore the previous binaries if startup or
               health fails.
  rollback     Restore the previous binaries (*.bak) and restart the service.
  uninstall    Stop and remove the service, binaries, PATH entry and the
               installer-managed PMP_SOCKET. Data/config are kept unless -Purge.
  doctor       Diagnose binaries, config, service, health, database and OpenUDS.
  version      Print the installed version marker.

Version and source:
  -Version TAG          Release tag, for example v2.0.0 (default: latest).
  -BaseUrl URL          Release download base URL (default: official GitHub
                        releases; must be https).
  -LocalBinary PATH     Use a local pmpd.exe (skips downloading the daemon).
  -LocalClient PATH     Use a local pmp.exe (skips downloading the client).
  -LocalAdmin PATH      Use a local pmp-admin.exe (skips downloading pmp-admin).

Paths and identity:
  -Prefix DIR           Binaries root; binaries go to DIR\bin.
                        Default: %ProgramFiles%\pmpd
                        (-UserMode: %LOCALAPPDATA%\Programs\pmpd).
  -DataDir DIR          Config/data root containing server_config.yml, data,
                        plugins, log and backups.
                        Default: %ProgramData%\pmpd
                        (-UserMode: %LOCALAPPDATA%\pmpd).
  -ServiceName NAME     Windows service name (default: pmpd).
  -ServiceAccount NAME  Service logon account (default: LocalSystem).
                        LocalSystem, LocalService and NetworkService are set
                        directly; other accounts must already be able to log on
                        as a service (for example a group managed service
                        account).
  -UserMode             Per-user install under %LOCALAPPDATA%: no service, no
                        health gate, no machine PMP_SOCKET, no admin required.
  -NoService            Install files and config without registering a service.
  -NoModifyPath         Do not add or remove user PATH entries.
  -Yes                  Confirm destructive actions (required for -Purge in
                        non-interactive mode).

Configuration:
  -DbUrl URL            PostgreSQL URL (postgres://...). Required for a fresh
                        install and when -ForceConfig rewrites the config.
  -DbUrlFile PATH       Read the PostgreSQL URL from the first non-empty line.
  -Port N               Game TCP port (default: 12346).
  -HttpPort N           HTTP health/API port (default: 12347).
  -HttpBind ADDR        HTTP bind address (default: 127.0.0.1).
  -ServerName NAME      Server display name (default: Phira-mp+).
  -AdminIds LIST        Comma-separated admin Phira IDs, for example "1,2".
  -ForceConfig          Replace an existing server_config.yml (the previous
                        file is copied to DataDir\backups).

Behaviour:
  -NonInteractive       Never prompt; fail instead.
  -DryRun               Print planned actions without changing anything.
  -SelfTest             Run the offline self-test (no network, no admin, no
                        service changes) and exit 0 on success.
  -Help, -h, -?         Show this help.

Layout:
  <Prefix>\bin\pmpd.exe, pmp.exe, pmp-admin.exe, VERSION
  <DataDir>\server_config.yml, data\, plugins\, log\, backups\

Service mode registers the service with the command line:
  "<Prefix>\bin\pmpd.exe" --service --config "<DataDir>\server_config.yml" --work-dir "<DataDir>"
with startup type Automatic, sets the machine environment variable PMP_SOCKET
to \\.\pipe\pmp-<sid>-<hash12> (where <hash12> is the first 12 lowercase hex
characters of SHA-256 over the UTF-8 service-account SID string), and waits for
/health/live and /health/ready before reporting success.

Exit codes: 0 success, 1 unexpected error/self-test failure, 2 usage,
4 download/checksum, 5 database/config, 6 config write, 7 service/install,
8 health.
'@
    Write-Host $usage
}

# ---- path helpers ------------------------------------------------------

function Join-WinPath {
    param([string]$Base, [string]$Child)
    if ([string]::IsNullOrEmpty($Base)) { return $Child }
    if ([string]::IsNullOrEmpty($Child)) { return $Base }
    return ($Base.TrimEnd([char[]]"\/") + '\' + $Child.TrimStart([char[]]"\/"))
}

function Join-NativePath {
    param([string[]]$Parts)
    $result = ''
    foreach ($part in $Parts) {
        if ([string]::IsNullOrEmpty($part)) { continue }
        if ($result.Length -eq 0) { $result = $part }
        else { $result = [System.IO.Path]::Combine($result, $part) }
    }
    return $result
}

function Test-IsWindows {
    return ([System.Environment]::OSVersion.Platform -eq [System.PlatformID]::Win32NT)
}

function Get-TempBasePath {
    if (-not [string]::IsNullOrWhiteSpace($env:TEMP)) { return $env:TEMP }
    if (-not [string]::IsNullOrWhiteSpace($env:TMP)) { return $env:TMP }
    $temp = [System.IO.Path]::GetTempPath()
    if ([string]::IsNullOrWhiteSpace($temp)) { return '.' }
    return $temp
}

function Get-ProgramFilesDir {
    if (-not [string]::IsNullOrEmpty($env:ProgramW6432)) { return $env:ProgramW6432 }
    if (-not [string]::IsNullOrEmpty($env:ProgramFiles)) { return $env:ProgramFiles }
    return 'C:\Program Files'
}

function Get-ProgramDataDir {
    if (-not [string]::IsNullOrEmpty($env:ProgramData)) { return $env:ProgramData }
    return 'C:\ProgramData'
}

function Get-LocalAppDataDir {
    if (-not [string]::IsNullOrEmpty($env:LOCALAPPDATA)) { return $env:LOCALAPPDATA }
    if (-not [string]::IsNullOrEmpty($env:USERPROFILE)) { return (Join-WinPath -Base $env:USERPROFILE -Child 'AppData\Local') }
    $folder = [Environment]::GetFolderPath([Environment+SpecialFolder]::LocalApplicationData)
    if (-not [string]::IsNullOrEmpty($folder)) { return $folder }
    return 'C:\Users\Default\AppData\Local'
}

function Normalize-DirectoryPath {
    param([string]$Path, [string]$Label)
    if ([string]::IsNullOrWhiteSpace($Path)) { Fail 2 ("missing value for {0}" -f $Label) -ShowUsage }
    $value = $Path.Trim()
    if ($value -match '[\r\n"]') { Fail 2 ("invalid {0}: contains unsupported characters" -f $Label) -ShowUsage }
    try { $value = [System.IO.Path]::GetFullPath($value) }
    catch { Fail 2 ("invalid {0}: {1}" -f $Label, $Path) -ShowUsage }
    while ($value.Length -gt 3 -and ($value.EndsWith('\') -or $value.EndsWith('/'))) {
        $value = $value.Substring(0, $value.Length - 1)
    }
    if ($value.Length -eq 2 -and $value[1] -eq ':') { $value = $value + '\' }
    return $value
}

function Get-DefaultPaths {
    param(
        [bool]$UserMode,
        [string]$ProgramFiles,
        [string]$ProgramData,
        [string]$LocalAppData
    )
    if ($UserMode) {
        return [pscustomobject]@{
            Prefix  = Join-WinPath -Base (Join-WinPath -Base $LocalAppData -Child 'Programs') -Child 'pmpd'
            DataDir = Join-WinPath -Base $LocalAppData -Child 'pmpd'
        }
    }
    return [pscustomobject]@{
        Prefix  = Join-WinPath -Base $ProgramFiles -Child 'pmpd'
        DataDir = Join-WinPath -Base $ProgramData -Child 'pmpd'
    }
}

function Resolve-Paths {
    param($Options, [bool]$UserMode)
    $defaults = Get-DefaultPaths -UserMode $UserMode -ProgramFiles (Get-ProgramFilesDir) -ProgramData (Get-ProgramDataDir) -LocalAppData (Get-LocalAppDataDir)
    $prefix = $defaults.Prefix
    $dataDir = $defaults.DataDir
    if ($Options.PrefixSet) { $prefix = Normalize-DirectoryPath -Path $Options.Prefix -Label '-Prefix' }
    if ($Options.DataDirSet) { $dataDir = Normalize-DirectoryPath -Path $Options.DataDir -Label '-DataDir' }
    return [pscustomobject]@{
        Prefix     = $prefix
        DataDir    = $dataDir
        BinDir     = Join-NativePath -Parts @($prefix, 'bin')
        ConfigPath = Join-NativePath -Parts @($dataDir, 'server_config.yml')
        DataSubDir = Join-NativePath -Parts @($dataDir, 'data')
        PluginsDir = Join-NativePath -Parts @($dataDir, 'plugins')
        LogDir     = Join-NativePath -Parts @($dataDir, 'log')
        BackupsDir = Join-NativePath -Parts @($dataDir, 'backups')
    }
}

# ---- option parsing and validation ------------------------------------

function Resolve-OptionName {
    param([string]$Raw)
    $name = $Raw.TrimStart('-').ToLowerInvariant()
    switch ($name) {
        'version'        { return 'Version' }
        'baseurl'        { return 'BaseUrl' }
        'localbinary'    { return 'LocalBinary' }
        'localclient'    { return 'LocalClient' }
        'localadmin'     { return 'LocalAdmin' }
        'prefix'         { return 'Prefix' }
        'datadir'        { return 'DataDir' }
        'dburl'          { return 'DbUrl' }
        'dburlfile'      { return 'DbUrlFile' }
        'port'           { return 'Port' }
        'httpport'       { return 'HttpPort' }
        'httpbind'       { return 'HttpBind' }
        'servername'     { return 'ServerName' }
        'adminids'       { return 'AdminIds' }
        'servicename'    { return 'ServiceName' }
        'serviceaccount' { return 'ServiceAccount' }
        'usermode'       { return 'UserMode' }
        'noservice'      { return 'NoService' }
        'nomodifypath'   { return 'NoModifyPath' }
        'forceconfig'    { return 'ForceConfig' }
        'purge'          { return 'Purge' }
        'noninteractive' { return 'NonInteractive' }
        'selftest'       { return 'SelfTest' }
        'dryrun'         { return 'DryRun' }
        'yes'            { return 'Yes' }
        'help'           { return 'Help' }
        'h'              { return 'Help' }
        '?'              { return 'Help' }
        default          { return $null }
    }
}

function Parse-Arguments {
    param([string[]]$Arguments)
    $opts = [pscustomobject]@{
        Command            = 'install'
        Version            = 'latest'
        VersionSet         = $false
        BaseUrl            = $script:DefaultBaseUrl
        BaseUrlSet         = $false
        LocalBinary        = ''
        LocalClient        = ''
        LocalAdmin         = ''
        Prefix             = ''
        PrefixSet          = $false
        DataDir            = ''
        DataDirSet         = $false
        DbUrl              = ''
        DbUrlFile          = ''
        Port               = [string]$script:DefaultGamePort
        HttpPort           = [string]$script:DefaultHttpPort
        HttpBind           = $script:DefaultHttpBind
        ServerName         = 'Phira-mp+'
        AdminIds           = ''
        ServiceName        = 'pmpd'
        ServiceAccount     = 'LocalSystem'
        ServiceAccountSet  = $false
        UserMode           = $false
        NoService          = $false
        NoModifyPath       = $false
        ForceConfig        = $false
        Purge              = $false
        NonInteractive     = $false
        SelfTest           = $false
        DryRun             = $false
        Yes                = $false
        Help               = $false
    }
    $positional = @()
    $i = 0
    while ($i -lt $Arguments.Count) {
        $arg = [string]$Arguments[$i]
        if ($arg -eq '--') {
            $i++
            while ($i -lt $Arguments.Count) {
                $positional += [string]$Arguments[$i]
                $i++
            }
            break
        }
        if ($arg.Length -gt 1 -and $arg.StartsWith('-')) {
            $name = Resolve-OptionName -Raw $arg
            if ($null -eq $name) { Fail 2 ("unknown option: {0}" -f $arg) -ShowUsage }
            switch ($name) {
                'Help'           { $opts.Help = $true; $i++ }
                'SelfTest'       { $opts.SelfTest = $true; $i++ }
                'UserMode'       { $opts.UserMode = $true; $i++ }
                'NoService'      { $opts.NoService = $true; $i++ }
                'NoModifyPath'   { $opts.NoModifyPath = $true; $i++ }
                'ForceConfig'    { $opts.ForceConfig = $true; $i++ }
                'Purge'          { $opts.Purge = $true; $i++ }
                'NonInteractive' { $opts.NonInteractive = $true; $i++ }
                'DryRun'         { $opts.DryRun = $true; $i++ }
                'Yes'            { $opts.Yes = $true; $i++ }
                default {
                    if ($i + 1 -ge $Arguments.Count) { Fail 2 ("missing value for {0}" -f $arg) -ShowUsage }
                    $value = [string]$Arguments[$i + 1]
                    switch ($name) {
                        'Version'        { $opts.Version = $value; $opts.VersionSet = $true }
                        'BaseUrl'        { $opts.BaseUrl = $value; $opts.BaseUrlSet = $true }
                        'LocalBinary'    { $opts.LocalBinary = $value }
                        'LocalClient'    { $opts.LocalClient = $value }
                        'LocalAdmin'     { $opts.LocalAdmin = $value }
                        'Prefix'         { $opts.Prefix = $value; $opts.PrefixSet = $true }
                        'DataDir'        { $opts.DataDir = $value; $opts.DataDirSet = $true }
                        'DbUrl'          { $opts.DbUrl = $value }
                        'DbUrlFile'      { $opts.DbUrlFile = $value }
                        'Port'           { $opts.Port = $value }
                        'HttpPort'       { $opts.HttpPort = $value }
                        'HttpBind'       { $opts.HttpBind = $value }
                        'ServerName'     { $opts.ServerName = $value }
                        'AdminIds'       { $opts.AdminIds = $value }
                        'ServiceName'    { $opts.ServiceName = $value }
                        'ServiceAccount' { $opts.ServiceAccount = $value; $opts.ServiceAccountSet = $true }
                        default          { Fail 2 ("unknown option: {0}" -f $arg) -ShowUsage }
                    }
                    $i += 2
                }
            }
        } else {
            $positional += $arg
            $i++
        }
    }
    if ($positional.Count -gt 1) {
        Fail 2 ("unexpected argument: {0}" -f $positional[1]) -ShowUsage
    }
    if ($positional.Count -eq 1) { $opts.Command = [string]$positional[0] }
    return $opts
}

function Assert-Command {
    param([string]$Command)
    if ($script:ValidCommands -notcontains $Command) {
        Fail 2 ("unknown command: '{0}' (expected install, upgrade, rollback, uninstall, doctor or version)" -f $Command) -ShowUsage
    }
}

function Assert-PortNumber {
    param([string]$Raw, [string]$Label, [int]$Min = 1, [int]$Max = 65535)
    $value = 0
    if ([string]::IsNullOrWhiteSpace($Raw) -or -not [int]::TryParse($Raw.Trim(), [ref]$value)) {
        Fail 2 ("invalid {0}: '{1}'" -f $Label, $Raw) -ShowUsage
    }
    if ($value -lt $Min -or $value -gt $Max) {
        Fail 2 ("invalid {0}: {1} (must be {2}-{3})" -f $Label, $value, $Min, $Max) -ShowUsage
    }
    return $value
}

function Assert-VersionTag {
    param([string]$Version)
    if ([string]::IsNullOrWhiteSpace($Version) -or $Version -notmatch '^v[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.-]+)?$') {
        Fail 2 ("invalid version tag: '{0}' (expected vX.Y.Z)" -f $Version) -ShowUsage
    }
}

function Resolve-ReleaseBaseUrl {
    param([string]$BaseUrl)
    $value = $BaseUrl
    if ([string]::IsNullOrWhiteSpace($value)) { $value = $script:DefaultBaseUrl }
    $value = $value.Trim()
    while ($value.EndsWith('/')) { $value = $value.Substring(0, $value.Length - 1) }
    $valid = $false
    if ($value -match '^https://[^/\s]+') {
        try {
            $uri = [System.Uri]$value
            if ($uri.Scheme -eq 'https' -and -not [string]::IsNullOrEmpty($uri.Host)) { $valid = $true }
        } catch { $valid = $false }
    }
    if (-not $valid) {
        Fail 2 ("invalid -BaseUrl '{0}': must be an https URL" -f $BaseUrl) -ShowUsage
    }
    return $value
}

function Assert-HttpBind {
    param([string]$Bind)
    $value = ''
    if ($null -ne $Bind) { $value = $Bind.Trim() }
    if ($value.Length -eq 0) { Fail 2 'invalid -HttpBind: must not be empty' -ShowUsage }
    if ($value -match '[\s/"]' -or $value.Contains('://')) {
        Fail 2 ("invalid -HttpBind '{0}': expected an IP address or host name" -f $Bind) -ShowUsage
    }
    return $value
}

function Assert-ServiceName {
    param([string]$Name)
    if ([string]::IsNullOrWhiteSpace($Name) -or $Name -notmatch '^[A-Za-z0-9][A-Za-z0-9._-]*$') {
        Fail 2 ("invalid -ServiceName '{0}': use letters, digits, '.', '_' or '-'" -f $Name) -ShowUsage
    }
    return $Name
}

function Assert-ServiceAccount {
    param([string]$Account)
    if ([string]::IsNullOrWhiteSpace($Account) -or $Account -match '[\r\n"]') {
        Fail 2 ("invalid -ServiceAccount '{0}'" -f $Account) -ShowUsage
    }
    $trimmed = $Account.Trim()
    if ($trimmed.Length -eq 0) { Fail 2 'invalid -ServiceAccount: must not be empty' -ShowUsage }
    return $trimmed
}

function Normalize-AdminIds {
    param([string]$Value)
    if ($null -eq $Value) { return '' }
    if ($Value.Trim().Length -eq 0) { return '' }
    $items = @()
    foreach ($raw in ($Value -split ',')) {
        $item = $raw.Trim()
        if ($item.Length -eq 0) { continue }
        if ($item -notmatch '^[0-9]+$') { Fail 2 ("invalid admin ID: '{0}'" -f $item) -ShowUsage }
        $num = 0
        if (-not [int]::TryParse($item, [ref]$num) -or $num -le 0) {
            Fail 2 ("invalid admin ID: '{0}' (must be a positive integer)" -f $item) -ShowUsage
        }
        $items += [string]$num
    }
    return ($items -join ',')
}

function Assert-DbUrlValue {
    param([string]$Value, [string]$Source)
    if ([string]::IsNullOrWhiteSpace($Value)) {
        Fail 5 ("database URL is missing ({0}); pass -DbUrl or -DbUrlFile" -f $Source) -ShowUsage
    }
    $trimmed = $Value.Trim()
    if ($trimmed -match '[\r\n]') { Fail 5 'database URL must not contain newlines' -ShowUsage }
    if ($trimmed -notmatch '^postgres(ql)?://[^\s/]+') {
        Fail 5 ("database URL must start with postgres:// or postgresql:// ({0})" -f $Source) -ShowUsage
    }
    return $trimmed
}

function Get-SafeDbDescription {
    param([string]$Url)
    if ([string]::IsNullOrWhiteSpace($Url)) { return 'missing' }
    try {
        $uri = [System.Uri]$Url.Trim()
        if ([string]::IsNullOrEmpty($uri.Host)) { return 'configured (unparseable URL)' }
        $hostPart = $uri.Host
        if ($uri.Port -gt 0) { $hostPart = $hostPart + ':' + $uri.Port }
        $path = $uri.AbsolutePath
        if ($null -eq $path) { $path = '' }
        return ('configured (' + $uri.Scheme + '://' + $hostPart + $path + ')')
    } catch {
        return 'configured (unparseable URL)'
    }
}

function New-Context {
    param($Options)
    Assert-Command -Command ([string]$Options.Command)
    if ([string]$Options.Version -ne 'latest') { Assert-VersionTag -Version ([string]$Options.Version) }
    $baseUrl = Resolve-ReleaseBaseUrl -BaseUrl ([string]$Options.BaseUrl)
    $port = Assert-PortNumber -Raw ([string]$Options.Port) -Label 'game port' -Min 1 -Max 65535
    $httpPort = Assert-PortNumber -Raw ([string]$Options.HttpPort) -Label 'HTTP port' -Min 1 -Max 65535
    $httpBind = Assert-HttpBind -Bind ([string]$Options.HttpBind)
    if ([string]::IsNullOrWhiteSpace([string]$Options.ServerName) -or ([string]$Options.ServerName) -match '[\r\n]') {
        Fail 2 'invalid -ServerName: must be non-empty and must not contain newlines' -ShowUsage
    }
    $adminIds = Normalize-AdminIds -Value ([string]$Options.AdminIds)
    $serviceName = Assert-ServiceName -Name ([string]$Options.ServiceName)
    $serviceAccount = Assert-ServiceAccount -Account ([string]$Options.ServiceAccount)
    if (-not [string]::IsNullOrWhiteSpace([string]$Options.DbUrl) -and ([string]$Options.DbUrl) -match '[\r\n]') {
        Fail 5 'database URL must not contain newlines' -ShowUsage
    }
    if (-not [string]::IsNullOrWhiteSpace([string]$Options.DbUrlFile) -and ([string]$Options.DbUrlFile) -match '[\r\n"]') {
        Fail 2 'invalid -DbUrlFile' -ShowUsage
    }
    $userMode = [bool]$Options.UserMode
    $noService = [bool]$Options.NoService
    $serviceEnabled = (-not $userMode) -and (-not $noService)
    $mode = 'system'
    if ($userMode) { $mode = 'user' }
    $paths = Resolve-Paths -Options $Options -UserMode $userMode
    return [pscustomobject]@{
        Command           = [string]$Options.Command
        Version           = [string]$Options.Version
        ResolvedVersion   = ''
        BaseUrl           = $baseUrl
        LocalBinary       = [string]$Options.LocalBinary
        LocalClient       = [string]$Options.LocalClient
        LocalAdmin        = [string]$Options.LocalAdmin
        DbUrl             = [string]$Options.DbUrl
        DbUrlFile         = [string]$Options.DbUrlFile
        Port              = $port
        HttpPort          = $httpPort
        HttpBind          = $httpBind
        ServerName        = [string]$Options.ServerName
        AdminIds          = $adminIds
        ServiceName       = $serviceName
        ServiceAccount    = $serviceAccount
        ServiceAccountSet = [bool]$Options.ServiceAccountSet
        UserMode          = $userMode
        NoService         = $noService
        ServiceEnabled    = $serviceEnabled
        Mode              = $mode
        NoModifyPath      = [bool]$Options.NoModifyPath
        ForceConfig       = [bool]$Options.ForceConfig
        Purge             = [bool]$Options.Purge
        NonInteractive    = [bool]$Options.NonInteractive
        DryRun            = [bool]$Options.DryRun
        Yes               = [bool]$Options.Yes
        Prefix            = $paths.Prefix
        DataDir           = $paths.DataDir
        BinDir            = $paths.BinDir
        ConfigPath        = $paths.ConfigPath
        DataSubDir        = $paths.DataSubDir
        PluginsDir        = $paths.PluginsDir
        LogDir            = $paths.LogDir
        BackupsDir        = $paths.BackupsDir
    }
}

# ---- release assets and checksums -------------------------------------

function Get-ReleaseAssetNames {
    return [pscustomobject]@{
        Daemon    = $script:AssetDaemon
        Client    = $script:AssetClient
        Admin     = $script:AssetAdmin
        Checksums = $script:AssetSums
        Installer = $script:AssetInstaller
    }
}

function Get-ReleaseAssetUrl {
    param([string]$BaseUrl, [string]$Version, [string]$Asset)
    $base = $BaseUrl
    while ($base.EndsWith('/')) { $base = $base.Substring(0, $base.Length - 1) }
    return ($base + '/' + $Version + '/' + $Asset)
}

function Get-TextSha256Hex {
    param([string]$Text)
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $bytes = $sha.ComputeHash([System.Text.Encoding]::UTF8.GetBytes($Text))
    } finally {
        $sha.Dispose()
    }
    return (-join ($bytes | ForEach-Object { $_.ToString('x2') }))
}

function Get-FileSha256Hex {
    param([string]$Path)
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { Fail 4 ("file not found for checksum: {0}" -f $Path) }
    $sha = [System.Security.Cryptography.SHA256]::Create()
    $hash = $null
    try {
        $stream = [System.IO.File]::Open($Path, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::Read)
        try {
            $hash = $sha.ComputeHash($stream)
        } finally {
            $stream.Dispose()
        }
    } catch {
        Fail 4 ("cannot read file for checksum: {0}: {1}" -f $Path, $_.Exception.Message)
    } finally {
        $sha.Dispose()
    }
    return (-join ($hash | ForEach-Object { $_.ToString('x2') }))
}

function Find-ChecksumEntry {
    param([string]$SumsPath, [string]$AssetName)
    if (-not (Test-Path -LiteralPath $SumsPath -PathType Leaf)) { return $null }
    $lines = [System.IO.File]::ReadAllLines($SumsPath, [System.Text.Encoding]::UTF8)
    foreach ($line in $lines) {
        $trimmed = $line.Trim()
        if ($trimmed.Length -eq 0 -or $trimmed.StartsWith('#')) { continue }
        $parts = @($trimmed -split '\s+')
        if ($parts.Count -lt 2) { continue }
        $hash = [string]$parts[0]
        $name = [string]$parts[1]
        if ($name.StartsWith('*')) { $name = $name.Substring(1) }
        if ($name -cne $AssetName) { continue }
        if ($hash -notmatch '^[0-9A-Fa-f]{64}$') {
            Fail 4 ("SHA256SUMS entry for {0} is malformed" -f $AssetName)
        }
        return $hash.ToLowerInvariant()
    }
    return $null
}

function Assert-ArtifactChecksum {
    param([string]$FilePath, [string]$SumsPath, [string]$AssetName)
    if (-not (Test-Path -LiteralPath $FilePath -PathType Leaf)) { Fail 4 ("artifact missing: {0}" -f $FilePath) }
    if (-not (Test-Path -LiteralPath $SumsPath -PathType Leaf)) { Fail 4 ("SHA256SUMS missing: {0}" -f $SumsPath) }
    $expected = Find-ChecksumEntry -SumsPath $SumsPath -AssetName $AssetName
    if ($null -eq $expected) { Fail 4 ("SHA256SUMS has no entry for {0}" -f $AssetName) }
    $actual = Get-FileSha256Hex -Path $FilePath
    if ($actual -cne $expected) { Fail 4 ("checksum mismatch for {0}" -f $AssetName) }
}

function ConvertTo-ResponseText {
    param($Content)
    if ($null -eq $Content) { return '' }
    if ($Content -is [byte[]]) { return [System.Text.Encoding]::UTF8.GetString($Content) }
    return [string]$Content
}

function Get-LatestReleaseTag {
    $resp = $null
    try {
        $resp = Invoke-WebRequest -UseBasicParsing -Uri $script:ApiLatest -Headers @{ 'User-Agent' = 'pmp-installer'; 'Accept' = 'application/vnd.github+json' } -TimeoutSec 30 -ErrorAction Stop
    } catch {
        Fail 4 ("cannot query latest release metadata ({0}): {1}; pass -Version vX.Y.Z (and local binaries for offline installs) to skip the lookup" -f $script:ApiLatest, $_.Exception.Message)
    }
    $tag = ''
    try {
        $release = (ConvertTo-ResponseText -Content $resp.Content) | ConvertFrom-Json
        $tag = [string]$release.tag_name
    } catch {
        Fail 4 'latest release metadata is not valid JSON'
    }
    if ($tag -notmatch '^v[0-9]+\.[0-9]+\.[0-9]+([-+][0-9A-Za-z.-]+)?$') {
        Fail 4 ("latest release has no usable tag: '{0}'" -f $tag)
    }
    return $tag
}

function Save-RemoteFile {
    param([string]$Uri, [string]$OutFile)
    try {
        Invoke-WebRequest -UseBasicParsing -Uri $Uri -OutFile $OutFile -Headers @{ 'User-Agent' = 'pmp-installer' } -TimeoutSec 300 -ErrorAction Stop
    } catch {
        Remove-Item -LiteralPath $OutFile -Force -ErrorAction SilentlyContinue
        Fail 4 ("download failed: {0} ({1})" -f $Uri, $_.Exception.Message)
    }
    if (-not (Test-Path -LiteralPath $OutFile -PathType Leaf)) {
        Fail 4 ("download failed: {0} (no file written)" -f $Uri)
    }
}

function Initialize-Tls {
    try {
        $current = [Net.ServicePointManager]::SecurityProtocol
        [Net.ServicePointManager]::SecurityProtocol = $current -bor [Net.SecurityProtocolType]::Tls12
    } catch { }
}

function Get-VersionMarker {
    param([string]$Version)
    if ([string]::IsNullOrEmpty($Version)) { return 'local' }
    if ($Version.StartsWith('v') -or $Version.StartsWith('V')) { return $Version.Substring(1) }
    return $Version
}

function Read-InstalledVersion {
    param([string]$BinDir)
    $path = Join-NativePath -Parts @($BinDir, 'VERSION')
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { return $null }
    try {
        $text = [System.IO.File]::ReadAllText($path, [System.Text.Encoding]::UTF8).Trim()
    } catch {
        return $null
    }
    if ($text.Length -eq 0) { return $null }
    return $text
}

function Resolve-OperationVersion {
    param($Context)
    if ($Context.Version -ne 'latest') { return $Context.Version }
    $allLocal = (-not [string]::IsNullOrWhiteSpace($Context.LocalBinary)) -and
                (-not [string]::IsNullOrWhiteSpace($Context.LocalClient)) -and
                (-not [string]::IsNullOrWhiteSpace($Context.LocalAdmin))
    if ($allLocal) {
        $installed = Read-InstalledVersion -BinDir $Context.BinDir
        if ($installed) { return ('v' + $installed) }
        return 'vlocal'
    }
    Write-Info 'resolving latest release version...'
    return (Get-LatestReleaseTag)
}

function Stage-ReleaseArtifacts {
    param($Context)
    $stageDir = Join-NativePath -Parts @((Get-TempBasePath), ('pmp-stage-' + [Guid]::NewGuid().ToString('N')))
    try {
        [void](New-Item -ItemType Directory -Force -Path $stageDir -ErrorAction Stop)
    } catch {
        Fail 4 ("cannot create staging directory {0}: {1}" -f $stageDir, $_.Exception.Message)
    }
    $assets = Get-ReleaseAssetNames
    $specs = @(
        @{ Kind = 'daemon'; Local = $Context.LocalBinary; Asset = $assets.Daemon; Target = 'pmpd.exe'; Label = 'pmpd' },
        @{ Kind = 'client'; Local = $Context.LocalClient; Asset = $assets.Client; Target = 'pmp.exe'; Label = 'pmp client' },
        @{ Kind = 'admin';  Local = $Context.LocalAdmin;  Asset = $assets.Admin;  Target = 'pmp-admin.exe'; Label = 'pmp-admin' }
    )
    $staged = @{}
    try {
        $needDownload = $false
        foreach ($spec in $specs) {
            if ([string]::IsNullOrWhiteSpace([string]$spec.Local)) { $needDownload = $true }
        }
        $sumsPath = Join-NativePath -Parts @($stageDir, 'SHA256SUMS')
        if ($needDownload) {
            $sumsUrl = Get-ReleaseAssetUrl -BaseUrl $Context.BaseUrl -Version $Context.ResolvedVersion -Asset $assets.Checksums
            Write-Info ("downloading {0}..." -f $assets.Checksums)
            Save-RemoteFile -Uri $sumsUrl -OutFile $sumsPath
        }
        foreach ($spec in $specs) {
            $dest = Join-NativePath -Parts @($stageDir, [string]$spec.Target)
            $localPath = [string]$spec.Local
            if (-not [string]::IsNullOrWhiteSpace($localPath)) {
                if (-not (Test-Path -LiteralPath $localPath -PathType Leaf)) {
                    Fail 4 ("local {0} binary not found: {1}" -f $spec.Label, $localPath)
                }
                try {
                    Copy-Item -LiteralPath $localPath -Destination $dest -Force -ErrorAction Stop
                } catch {
                    Fail 4 ("cannot copy local {0} binary {1}: {2}" -f $spec.Label, $localPath, $_.Exception.Message)
                }
                Write-Info ("using local {0}: {1}" -f $spec.Label, $localPath)
            } else {
                $url = Get-ReleaseAssetUrl -BaseUrl $Context.BaseUrl -Version $Context.ResolvedVersion -Asset ([string]$spec.Asset)
                Write-Info ("downloading {0} ({1})..." -f $spec.Asset, $Context.ResolvedVersion)
                Save-RemoteFile -Uri $url -OutFile $dest
                Assert-ArtifactChecksum -FilePath $dest -SumsPath $sumsPath -AssetName ([string]$spec.Asset)
                Write-Info ("checksum verified: {0}" -f $spec.Asset)
            }
            $staged[[string]$spec.Kind] = $dest
        }
        return [pscustomobject]@{
            StageDir = $stageDir
            Daemon   = [string]$staged['daemon']
            Client   = [string]$staged['client']
            Admin    = [string]$staged['admin']
        }
    } catch {
        Remove-Item -LiteralPath $stageDir -Recurse -Force -ErrorAction SilentlyContinue
        throw
    }
}

# ---- config rendering and reading -------------------------------------

function ConvertTo-YamlQuoted {
    param([string]$Value)
    if ($null -eq $Value) { $Value = '' }
    if ($Value -match '[\r\n]') { Fail 6 'config value must not contain newlines' }
    $escaped = $Value.Replace('\', '\\').Replace('"', '\"')
    return ('"' + $escaped + '"')
}

function Render-ServerConfig {
    param(
        [string]$Version,
        [int]$Port,
        [int]$HttpPort,
        [string]$HttpBind,
        [string]$DbUrl,
        [string]$ServerName,
        [string]$AdminIds
    )
    $ids = Normalize-AdminIds -Value $AdminIds
    $lines = @()
    $lines += ('# Generated by install.ps1 for ' + $Version)
    $lines += '# Authoritative server config; see docs/deployment.md.'
    $lines += ('port: ' + $Port)
    $lines += ('http_port: ' + $HttpPort)
    $lines += ('http_bind_address: ' + (ConvertTo-YamlQuoted -Value $HttpBind))
    $lines += ('database_url: ' + (ConvertTo-YamlQuoted -Value $DbUrl))
    $lines += ('server_name: ' + (ConvertTo-YamlQuoted -Value $ServerName))
    if ($ids.Length -gt 0) { $lines += ('admin_phira_ids: [' + $ids + ']') }
    return (($lines -join "`n") + "`n")
}

function ConvertFrom-YamlScalar {
    param([string]$Raw)
    if ($null -eq $Raw) { return '' }
    $value = $Raw.Trim()
    if ($value.Length -eq 0) { return '' }
    if ($value.StartsWith('"')) {
        $sb = New-Object System.Text.StringBuilder
        $i = 1
        while ($i -lt $value.Length) {
            $ch = [string]$value[$i]
            if ($ch -eq '\') {
                if ($i + 1 -lt $value.Length) {
                    $next = [string]$value[$i + 1]
                    if ($next -eq 'n') { [void]$sb.Append("`n") }
                    elseif ($next -eq 'r') { [void]$sb.Append("`r") }
                    elseif ($next -eq 't') { [void]$sb.Append("`t") }
                    else { [void]$sb.Append($next) }
                    $i += 2
                    continue
                }
                [void]$sb.Append($ch)
                $i++
                continue
            }
            if ($ch -eq '"') { return $sb.ToString() }
            [void]$sb.Append($ch)
            $i++
        }
        return $sb.ToString()
    }
    if ($value.StartsWith("'")) {
        $sb = New-Object System.Text.StringBuilder
        $i = 1
        while ($i -lt $value.Length) {
            $ch = [string]$value[$i]
            if ($ch -eq "'") {
                if ($i + 1 -lt $value.Length -and [string]$value[$i + 1] -eq "'") {
                    [void]$sb.Append("'")
                    $i += 2
                    continue
                }
                return $sb.ToString()
            }
            [void]$sb.Append($ch)
            $i++
        }
        return $sb.ToString()
    }
    $stripped = [regex]::Replace($value, '\s+#.*$', '')
    return $stripped.Trim()
}

function Get-ConfigValue {
    param([string]$Path, [string]$Key)
    if ([string]::IsNullOrEmpty($Path)) { return $null }
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { return $null }
    $lines = $null
    try {
        $lines = [System.IO.File]::ReadAllLines($Path, [System.Text.Encoding]::UTF8)
    } catch {
        return $null
    }
    $pattern = '^\s*' + [regex]::Escape($Key) + '\s*:\s*(.*)$'
    foreach ($line in $lines) {
        if ($line -match $pattern) {
            return (ConvertFrom-YamlScalar -Raw ([string]$Matches[1]))
        }
    }
    return $null
}

function Write-ServerConfig {
    param([string]$Path, [string]$Content, [bool]$Force, [string]$BackupsDir = '')
    $tmp = $null
    $existing = Test-Path -LiteralPath $Path -PathType Leaf
    if ($existing -and -not $Force) {
        Write-Info "keeping existing config $Path (use -ForceConfig to replace)"
        return $false
    }
    if ($existing -and $Force -and -not [string]::IsNullOrWhiteSpace($BackupsDir)) {
        try {
            if (-not (Test-Path -LiteralPath $BackupsDir)) { [void](New-Item -ItemType Directory -Force -Path $BackupsDir -ErrorAction Stop) }
            $stamp = [DateTime]::UtcNow.ToString('yyyyMMddTHHmmssZ')
            $backup = Join-NativePath -Parts @($BackupsDir, ('server_config.' + $stamp + '.yml'))
            Copy-Item -LiteralPath $Path -Destination $backup -Force -ErrorAction Stop
        } catch {
            Write-Warn ("could not back up existing config: " + $_.Exception.Message)
        }
    }
    try {
        $parent = Split-Path -Parent $Path
        if ($parent -and -not (Test-Path -LiteralPath $parent)) { [void](New-Item -ItemType Directory -Force -Path $parent -ErrorAction Stop) }
        $tmp = $Path + '.tmp.' + $PID
        [System.IO.File]::WriteAllText($tmp, $Content, [System.Text.UTF8Encoding]::new($false))
        Move-Item -LiteralPath $tmp -Destination $Path -Force -ErrorAction Stop
    } catch {
        if ($tmp) { Remove-Item -LiteralPath $tmp -Force -ErrorAction SilentlyContinue }
        Fail 6 ("cannot write config {0}: {1}" -f $Path, $_.Exception.Message)
    }
    Write-Info "wrote config $Path"
    return $true
}

function Resolve-InstallDbUrl {
    param($Context, [bool]$ConfigWillBeWritten)
    if (-not $ConfigWillBeWritten) {
        $existing = Get-ConfigValue -Path $Context.ConfigPath -Key 'database_url'
        if ([string]::IsNullOrWhiteSpace([string]$existing)) {
            Fail 5 ("existing config {0} has no database_url; pass -ForceConfig with -DbUrl or -DbUrlFile to replace it" -f $Context.ConfigPath)
        }
        $null = Assert-DbUrlValue -Value ([string]$existing) -Source ('existing config ' + $Context.ConfigPath)
        return $null
    }
    if (-not [string]::IsNullOrWhiteSpace($Context.DbUrl)) {
        return (Assert-DbUrlValue -Value $Context.DbUrl -Source '-DbUrl')
    }
    if (-not [string]::IsNullOrWhiteSpace($Context.DbUrlFile)) {
        if (-not (Test-Path -LiteralPath $Context.DbUrlFile -PathType Leaf)) {
            Fail 5 ("cannot read -DbUrlFile: {0}" -f $Context.DbUrlFile) -ShowUsage
        }
        $raw = $null
        try {
            $raw = [System.IO.File]::ReadAllText($Context.DbUrlFile, [System.Text.Encoding]::UTF8)
        } catch {
            Fail 5 ("cannot read -DbUrlFile: {0}" -f $Context.DbUrlFile) -ShowUsage
        }
        foreach ($line in ($raw -split "`r?`n")) {
            $trimmed = $line.Trim()
            if ($trimmed.Length -gt 0) { return (Assert-DbUrlValue -Value $trimmed -Source '-DbUrlFile') }
        }
        Fail 5 ("-DbUrlFile is empty: {0}" -f $Context.DbUrlFile) -ShowUsage
    }
    Fail 5 "database URL missing: pass -DbUrl 'postgres://user:pass@host:5432/db' or -DbUrlFile PATH" -ShowUsage
}

function Test-ConfigHttpDisabled {
    param([string]$ConfigPath)
    $raw = Get-ConfigValue -Path $ConfigPath -Key 'http_port'
    if ($null -eq $raw) { return $false }
    $value = 0
    if ([int]::TryParse(([string]$raw).Trim(), [ref]$value)) { return ($value -eq 0) }
    return $false
}

function Get-HealthBaseUrlFromParts {
    param([string]$Bind, [int]$Port)
    $hostPart = $Bind
    if ([string]::IsNullOrWhiteSpace($hostPart)) { $hostPart = '127.0.0.1' }
    if ($hostPart -eq '0.0.0.0' -or $hostPart -eq '::' -or $hostPart -eq '[::]' -or $hostPart -eq '*') { $hostPart = '127.0.0.1' }
    if ($hostPart -eq '::1') { $hostPart = '[::1]' }
    if ($hostPart -eq '[::]') { $hostPart = '127.0.0.1' }
    return ('http://' + $hostPart + ':' + $Port)
}

function Get-HealthBaseUrl {
    param([string]$ConfigPath, [int]$FallbackPort, [string]$FallbackBind)
    $port = $FallbackPort
    $bind = $FallbackBind
    if (-not [string]::IsNullOrEmpty($ConfigPath) -and (Test-Path -LiteralPath $ConfigPath -PathType Leaf)) {
        $cfgPort = Get-ConfigValue -Path $ConfigPath -Key 'http_port'
        if ($null -ne $cfgPort -and ([string]$cfgPort).Trim() -match '^[0-9]+$') {
            $n = 0
            if ([int]::TryParse(([string]$cfgPort).Trim(), [ref]$n) -and $n -ge 1 -and $n -le 65535) { $port = $n }
        }
        $cfgBind = Get-ConfigValue -Path $ConfigPath -Key 'http_bind_address'
        if ($null -ne $cfgBind -and ([string]$cfgBind).Trim().Length -gt 0) { $bind = ([string]$cfgBind).Trim() }
    }
    return (Get-HealthBaseUrlFromParts -Bind $bind -Port $port)
}
# ---- user PATH helpers -------------------------------------------------

function Normalize-PathEntryForCompare {
    param([string]$Entry)
    $value = ''
    if ($null -ne $Entry) { $value = $Entry.Trim() }
    if ($value.Length -ge 2 -and $value.StartsWith('"') -and $value.EndsWith('"')) {
        $value = $value.Substring(1, $value.Length - 2).Trim()
    }
    while ($value.Length -gt 3 -and ($value.EndsWith('\') -or $value.EndsWith('/'))) {
        $value = $value.Substring(0, $value.Length - 1)
    }
    return $value
}

function Split-PathEntries {
    param([string]$PathValue)
    $out = @()
    if ([string]::IsNullOrEmpty($PathValue)) { return $out }
    foreach ($raw in ($PathValue -split ';')) {
        $item = $raw.Trim()
        if ($item.Length -gt 0) { $out += $item }
    }
    return $out
}

function Test-PathEntryPresent {
    param([string]$CurrentPath, [string]$Entry)
    $target = Normalize-PathEntryForCompare -Entry $Entry
    foreach ($item in @(Split-PathEntries -PathValue $CurrentPath)) {
        if ([System.StringComparer]::OrdinalIgnoreCase.Equals((Normalize-PathEntryForCompare -Entry $item), $target)) { return $true }
    }
    return $false
}

function Merge-PathEntry {
    param([string]$CurrentPath, [string]$Entry)
    $newEntry = ''
    if ($null -ne $Entry) { $newEntry = $Entry.Trim() }
    if ($newEntry.Length -eq 0) { return $CurrentPath }
    $entries = @(Split-PathEntries -PathValue $CurrentPath)
    $target = Normalize-PathEntryForCompare -Entry $newEntry
    foreach ($item in $entries) {
        if ([System.StringComparer]::OrdinalIgnoreCase.Equals((Normalize-PathEntryForCompare -Entry $item), $target)) {
            return ($entries -join ';')
        }
    }
    $entries += $newEntry
    return ($entries -join ';')
}

function Remove-PathEntry {
    param([string]$CurrentPath, [string]$Entry)
    $target = Normalize-PathEntryForCompare -Entry $Entry
    $kept = @()
    foreach ($item in @(Split-PathEntries -PathValue $CurrentPath)) {
        if (-not [System.StringComparer]::OrdinalIgnoreCase.Equals((Normalize-PathEntryForCompare -Entry $item), $target)) {
            $kept += $item
        }
    }
    return ($kept -join ';')
}

function Get-UserPathValue {
    $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $false)
    if ($null -eq $key) { return '' }
    try {
        $raw = $key.GetValue('Path', $null, [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
        if ($null -eq $raw) { return '' }
        return [string]$raw
    } finally {
        $key.Close()
    }
}

function Set-UserPathValue {
    param([string]$Value)
    $key = $null
    try {
        $key = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey('Environment', $true)
        if ($null -eq $key) { $key = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey('Environment') }
        if ($null -eq $key) { throw 'cannot open HKCU\Environment' }
        $kind = [Microsoft.Win32.RegistryValueKind]::ExpandString
        try {
            $existingKind = $key.GetValueKind('Path')
            if ($existingKind -eq [Microsoft.Win32.RegistryValueKind]::String) { $kind = [Microsoft.Win32.RegistryValueKind]::String }
        } catch { }
        $key.SetValue('Path', $Value, $kind)
    } catch {
        Fail 7 ("cannot update user PATH: " + $_.Exception.Message)
    } finally {
        if ($null -ne $key) { $key.Close() }
    }
}

function Add-UserPathEntry {
    param([string]$Entry)
    if (-not (Test-IsWindows)) {
        Write-Warn 'PATH update skipped (not running on Windows)'
        return
    }
    $current = Get-UserPathValue
    if (Test-PathEntryPresent -CurrentPath $current -Entry $Entry) {
        Write-Info "PATH already contains $Entry"
    } else {
        $updated = Merge-PathEntry -CurrentPath $current -Entry $Entry
        Set-UserPathValue -Value $updated
        Write-Info "added $Entry to the user PATH (new terminals)"
    }
    if (-not (Test-PathEntryPresent -CurrentPath $env:Path -Entry $Entry)) {
        $env:Path = Merge-PathEntry -CurrentPath $env:Path -Entry $Entry
    }
}

function Remove-UserPathEntry {
    param([string]$Entry)
    if (-not (Test-IsWindows)) {
        Write-Warn 'PATH cleanup skipped (not running on Windows)'
        return $false
    }
    $current = Get-UserPathValue
    if (-not (Test-PathEntryPresent -CurrentPath $current -Entry $Entry)) {
        Write-Info "PATH does not contain $Entry; nothing to remove"
        return $false
    }
    $updated = Remove-PathEntry -CurrentPath $current -Entry $Entry
    Set-UserPathValue -Value $updated
    Write-Info "removed $Entry from the user PATH"
    return $true
}

# ---- OpenUDS endpoint and service account ------------------------------

function Get-CanonicalServiceAccount {
    param([string]$Account)
    $value = ''
    if ($null -ne $Account) { $value = $Account.Trim() }
    if ($value.Length -eq 0) { return $value }
    $lower = $value.ToLowerInvariant()
    if ($lower -eq 'localsystem' -or $lower -eq 'system' -or $lower -eq 'nt authority\system' -or $lower -eq '.\localsystem') { return 'LocalSystem' }
    if ($lower -eq 'localservice' -or $lower -eq 'nt authority\localservice' -or $lower -eq '.\localservice') { return 'NT AUTHORITY\LocalService' }
    if ($lower -eq 'networkservice' -or $lower -eq 'nt authority\networkservice' -or $lower -eq '.\networkservice') { return 'NT AUTHORITY\NetworkService' }
    return $value
}

function Resolve-ServiceSid {
    param([string]$ServiceAccount)
    if ([string]::IsNullOrWhiteSpace($ServiceAccount)) { Fail 2 'service account must not be empty' }
    $canonical = Get-CanonicalServiceAccount -Account $ServiceAccount
    if ($canonical -eq 'LocalSystem') { return 'S-1-5-18' }
    if ($canonical -eq 'NT AUTHORITY\LocalService') { return 'S-1-5-19' }
    if ($canonical -eq 'NT AUTHORITY\NetworkService') { return 'S-1-5-20' }
    $lookup = $ServiceAccount.Trim()
    try {
        $account = New-Object System.Security.Principal.NTAccount -ArgumentList $lookup
        $sid = $account.Translate([System.Security.Principal.SecurityIdentifier])
        return [string]$sid.Value
    } catch {
        Fail 2 ("cannot resolve SID for service account '{0}': {1}" -f $ServiceAccount, $_.Exception.Message)
    }
}

function Get-ShortSidHash {
    param([string]$Sid)
    return (Get-TextSha256Hex -Text $Sid).Substring(0, 12)
}

function Get-OpenUdsPipeName {
    param([string]$Sid)
    return ('pmp-' + $Sid + '-' + (Get-ShortSidHash -Sid $Sid))
}

function Get-OpenUdsPipePath {
    param([string]$Sid)
    return ('\\.\pipe\' + (Get-OpenUdsPipeName -Sid $Sid))
}

function Set-OpenUdsEnvironment {
    param([string]$Account)
    $sid = Resolve-ServiceSid -ServiceAccount $Account
    $pipe = Get-OpenUdsPipePath -Sid $sid
    try {
        [Environment]::SetEnvironmentVariable('PMP_SOCKET', $pipe, [EnvironmentVariableTarget]::Machine)
    } catch {
        Fail 7 ("cannot set machine environment variable PMP_SOCKET: " + $_.Exception.Message)
    }
    $readBack = [Environment]::GetEnvironmentVariable('PMP_SOCKET', [EnvironmentVariableTarget]::Machine)
    if ($readBack -ne $pipe) {
        Fail 7 'machine PMP_SOCKET was not persisted (administrator privileges are required)'
    }
    $env:PMP_SOCKET = $pipe
    Write-Info "OpenUDS endpoint: $pipe (machine PMP_SOCKET)"
    return $pipe
}

function Remove-InstalledOpenUdsEnvironment {
    param([string]$Account)
    $current = [Environment]::GetEnvironmentVariable('PMP_SOCKET', [EnvironmentVariableTarget]::Machine)
    if ([string]::IsNullOrEmpty($current)) {
        Write-Info 'machine PMP_SOCKET is not set; nothing to remove'
        return $false
    }
    $sid = $null
    try {
        $sid = Resolve-ServiceSid -ServiceAccount $Account
    } catch {
        Write-Warn ("cannot resolve the SID for '{0}'; leaving machine PMP_SOCKET unchanged" -f $Account)
        return $false
    }
    $expected = Get-OpenUdsPipePath -Sid $sid
    if ($current -ne $expected) {
        Write-Warn 'keeping machine PMP_SOCKET: it differs from the installer-managed value for this service account'
        return $false
    }
    try {
        [Environment]::SetEnvironmentVariable('PMP_SOCKET', $null, [EnvironmentVariableTarget]::Machine)
    } catch {
        Fail 7 ("cannot remove machine PMP_SOCKET: " + $_.Exception.Message)
    }
    $env:PMP_SOCKET = $null
    $readBack = [Environment]::GetEnvironmentVariable('PMP_SOCKET', [EnvironmentVariableTarget]::Machine)
    if (-not [string]::IsNullOrEmpty($readBack)) {
        Fail 7 'machine PMP_SOCKET is still set after removal'
    }
    Write-Info 'removed machine PMP_SOCKET (installer-managed OpenUDS endpoint)'
    return $true
}

# ---- service and health helpers ---------------------------------------

function Test-Administrator {
    try {
        $identity = [System.Security.Principal.WindowsIdentity]::GetCurrent()
        $principal = [System.Security.Principal.WindowsPrincipal]::new($identity)
        return $principal.IsInRole([System.Security.Principal.WindowsBuiltInRole]::Administrator)
    } catch {
        return $false
    }
}

function Assert-Administrator {
    param([string]$Action)
    if (-not (Test-Administrator)) {
        Fail 7 ("administrator privileges are required to {0}; run an elevated PowerShell, or use -UserMode for a per-user install" -f $Action)
    }
}

function Invoke-ScExe {
    param([string[]]$ScArguments)
    $output = & sc.exe @ScArguments 2>&1
    $code = $LASTEXITCODE
    $text = (@($output) | ForEach-Object { [string]$_ }) -join "`n"
    return [pscustomobject]@{ ExitCode = $code; Output = $text }
}

function Get-ServiceLogonAccount {
    param([string]$Name)
    try {
        $filter = "Name='" + $Name.Replace("'", "''") + "'"
        $svc = Get-CimInstance -ClassName Win32_Service -Filter $filter -ErrorAction Stop
        if ($null -ne $svc -and -not [string]::IsNullOrEmpty([string]$svc.StartName)) {
            return [string]$svc.StartName
        }
    } catch { }
    return $null
}

function Resolve-EffectiveServiceAccount {
    param($Context)
    if ($Context.ServiceAccountSet) { return (Get-CanonicalServiceAccount -Account $Context.ServiceAccount) }
    $installed = $null
    try { $installed = Get-ServiceLogonAccount -Name $Context.ServiceName } catch { $installed = $null }
    if (-not [string]::IsNullOrEmpty([string]$installed)) {
        return (Get-CanonicalServiceAccount -Account ([string]$installed))
    }
    return (Get-CanonicalServiceAccount -Account $Context.ServiceAccount)
}

function Get-ServiceBinaryPath {
    param([string]$Prefix, [string]$DataDir)
    $exe = Join-WinPath -Base (Join-WinPath -Base $Prefix -Child 'bin') -Child 'pmpd.exe'
    $config = Join-WinPath -Base $DataDir -Child 'server_config.yml'
    return ('"' + $exe + '" --service --config "' + $config + '" --work-dir "' + $DataDir + '"')
}

function Invoke-HealthRequest {
    param([string]$Uri, [int]$TimeoutSec = 5)
    try {
        $resp = Invoke-WebRequest -UseBasicParsing -Uri $Uri -TimeoutSec $TimeoutSec -ErrorAction Stop
        return [pscustomobject]@{
            Ok         = $true
            StatusCode = [int]$resp.StatusCode
            Body       = (ConvertTo-ResponseText -Content $resp.Content)
            Error      = ''
        }
    } catch {
        $status = 0
        try {
            if ($null -ne $_.Exception -and $null -ne $_.Exception.Response) {
                $status = [int]$_.Exception.Response.StatusCode
            }
        } catch { $status = 0 }
        return [pscustomobject]@{
            Ok         = $false
            StatusCode = $status
            Body       = ''
            Error      = [string]$_.Exception.Message
        }
    }
}

function Test-ReadyBody {
    param([string]$Body)
    if ([string]::IsNullOrEmpty($Body)) { return $false }
    try {
        $payload = $Body | ConvertFrom-Json
        return ([string]$payload.status -eq 'ready')
    } catch {
        return $false
    }
}

function Get-LiveBodyOk {
    param($Result)
    if (-not $Result.Ok) { return $false }
    return (([string]$Result.Body).Trim() -eq 'live')
}

function Wait-ServiceHealth {
    param([string]$BaseUrl, [int]$TimeoutSec)
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    while ($true) {
        $live = Invoke-HealthRequest -Uri ($BaseUrl + '/health/live') -TimeoutSec 5
        $ready = Invoke-HealthRequest -Uri ($BaseUrl + '/health/ready') -TimeoutSec 5
        if ((Get-LiveBodyOk -Result $live) -and $ready.Ok -and (Test-ReadyBody -Body $ready.Body)) {
            Write-Info 'health checks passed (/health/live + /health/ready)'
            return $true
        }
        if ((Get-Date) -ge $deadline) { break }
        Start-Sleep -Seconds 2
    }
    return $false
}

function Show-ServiceDiagnostics {
    param($Context)
    Write-Err ("service diagnostics for '{0}' (installation is not healthy):" -f $Context.ServiceName)
    try {
        $svc = Get-Service -Name $Context.ServiceName -ErrorAction SilentlyContinue
        if ($null -ne $svc) { Write-Host ("  Get-Service: Name={0} Status={1}" -f $svc.Name, $svc.Status) }
        else { Write-Host ("  Get-Service: {0} is not installed" -f $Context.ServiceName) }
    } catch {
        Write-Host ("  Get-Service failed: " + $_.Exception.Message)
    }
    try {
        $q = Invoke-ScExe -ScArguments @('query', $Context.ServiceName)
        Write-Host ("  sc.exe query (exit {0}):" -f $q.ExitCode)
        foreach ($line in ($q.Output -split "`r?`n")) {
            if ($line.Trim().Length -gt 0) { Write-Host ("    " + $line.TrimEnd()) }
        }
        $qc = Invoke-ScExe -ScArguments @('qc', $Context.ServiceName)
        Write-Host ("  sc.exe qc (exit {0}):" -f $qc.ExitCode)
        foreach ($line in ($qc.Output -split "`r?`n")) {
            if ($line.Trim().Length -gt 0) { Write-Host ("    " + $line.TrimEnd()) }
        }
    } catch {
        Write-Host ("  sc.exe diagnostics failed: " + $_.Exception.Message)
    }
    $logDir = Join-NativePath -Parts @($Context.DataDir, 'log')
    if (Test-Path -LiteralPath $logDir -PathType Container) {
        $files = @(Get-ChildItem -LiteralPath $logDir -File -ErrorAction SilentlyContinue | Sort-Object LastWriteTime -Descending | Select-Object -First 3)
        if ($files.Count -eq 0) {
            Write-Host ("  logs: no files in {0}" -f $logDir)
        }
        foreach ($file in $files) {
            Write-Host ("  --- log tail: {0} ---" -f $file.FullName)
            try {
                foreach ($line in @(Get-Content -LiteralPath $file.FullName -Tail 40 -ErrorAction Stop)) {
                    Write-Host ("    " + [string]$line)
                }
            } catch {
                Write-Host ("    (cannot read log: " + $_.Exception.Message + ")")
            }
        }
    } else {
        Write-Host ("  logs: {0} does not exist" -f $logDir)
    }
}

function Stop-PmpService {
    param([string]$Name, [int]$TimeoutSec = 30)
    $svc = Get-Service -Name $Name -ErrorAction SilentlyContinue
    if ($null -eq $svc) { return }
    if ([string]$svc.Status -eq 'Stopped') { return }
    try {
        Stop-Service -Name $Name -Force -ErrorAction Stop
    } catch {
        [void](Invoke-ScExe -ScArguments @('stop', $Name))
    }
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    while ($true) {
        $svc = Get-Service -Name $Name -ErrorAction SilentlyContinue
        if ($null -eq $svc) { return }
        if ([string]$svc.Status -eq 'Stopped') { return }
        if ((Get-Date) -ge $deadline) {
            Fail 7 ("service {0} did not stop within {1}s (status: {2})" -f $Name, $TimeoutSec, $svc.Status)
        }
        Start-Sleep -Milliseconds 500
    }
}

function Start-PmpService {
    param([string]$Name, [int]$TimeoutSec = 45)
    try {
        Start-Service -Name $Name -ErrorAction Stop
    } catch {
        return $false
    }
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    while ($true) {
        $svc = Get-Service -Name $Name -ErrorAction SilentlyContinue
        if ($null -ne $svc -and [string]$svc.Status -eq 'Running') { return $true }
        if ((Get-Date) -ge $deadline) { return $false }
        Start-Sleep -Milliseconds 500
    }
}

function Remove-PmpService {
    param([string]$Name, [int]$TimeoutSec = 20)
    $svc = Get-Service -Name $Name -ErrorAction SilentlyContinue
    if ($null -eq $svc) { return }
    Stop-PmpService -Name $Name
    $result = Invoke-ScExe -ScArguments @('delete', $Name)
    if ($result.ExitCode -ne 0 -and $result.ExitCode -ne 1060 -and $result.ExitCode -ne 1072) {
        Fail 7 ("failed to delete service {0} (sc.exe exit {1}): {2}" -f $Name, $result.ExitCode, $result.Output)
    }
    $deadline = (Get-Date).AddSeconds($TimeoutSec)
    while ($true) {
        # 1060 = service does not exist. While the SCM marks a service for
        # deletion, query returns 1072 (or another transient error): keep waiting.
        $query = Invoke-ScExe -ScArguments @('query', $Name)
        if ($query.ExitCode -eq 1060) { return }
        if ((Get-Date) -ge $deadline) {
            Fail 7 ("service {0} is still registered after delete (it may be marked for deletion; close Service Manager or other handles and retry): {1}" -f $Name, $query.Output)
        }
        Start-Sleep -Milliseconds 500
    }
}

function Register-PmpService {
    param(
        [string]$Name,
        [string]$BinaryPath,
        [string]$DisplayName,
        [string]$Description,
        [string]$Account
    )
    if ($null -ne (Get-Service -Name $Name -ErrorAction SilentlyContinue)) {
        Remove-PmpService -Name $Name
    }
    try {
        New-Service -Name $Name -BinaryPathName $BinaryPath -DisplayName $DisplayName -StartupType Automatic -ErrorAction Stop | Out-Null
    } catch {
        Fail 7 ("failed to register service {0}: {1}" -f $Name, $_.Exception.Message)
    }
    $canonical = Get-CanonicalServiceAccount -Account $Account
    if ($canonical -ne 'LocalSystem') {
        try {
            $filter = "Name='" + $Name.Replace("'", "''") + "'"
            $svc = Get-CimInstance -ClassName Win32_Service -Filter $filter -ErrorAction Stop
            Invoke-CimMethod -InputObject $svc -MethodName Change -Arguments @{ StartName = $canonical } -ErrorAction Stop | Out-Null
        } catch {
            Fail 7 ("failed to set service logon account '{0}' for {1}: {2}" -f $canonical, $Name, $_.Exception.Message)
        }
    }
    $described = Invoke-ScExe -ScArguments @('description', $Name, $Description)
    if ($described.ExitCode -ne 0) {
        Fail 7 ("failed to set service description for {0} (sc.exe exit {1}): {2}" -f $Name, $described.ExitCode, $described.Output)
    }
    Write-Info ("registered service {0} (startup: Automatic, account: {1})" -f $Name, $canonical)
}

# ---- binaries, backups and snapshots -----------------------------------

function Get-BackupPath {
    param([string]$Path)
    return ($Path + '.bak')
}

function Get-LegacyBackupName {
    param([string]$BinaryName)
    if ($BinaryName -eq 'pmpd.exe') { return 'pmpd.bak' }
    if ($BinaryName -eq 'pmp.exe') { return 'pmp.bak' }
    if ($BinaryName -eq 'pmp-admin.exe') { return 'pmp-admin.bak' }
    return $null
}

function Get-ExistingBackupPath {
    param([string]$BinDir, [string]$BinaryName)
    $primary = Get-BackupPath -Path (Join-NativePath -Parts @($BinDir, $BinaryName))
    if (Test-Path -LiteralPath $primary -PathType Leaf) { return $primary }
    $legacyName = Get-LegacyBackupName -BinaryName $BinaryName
    if ($legacyName) {
        $legacy = Join-NativePath -Parts @($BinDir, $legacyName)
        if (Test-Path -LiteralPath $legacy -PathType Leaf) { return $legacy }
    }
    return $null
}

function Backup-InstalledBinaries {
    param([string]$BinDir)
    $count = 0
    foreach ($name in @('pmpd.exe', 'pmp.exe', 'pmp-admin.exe', 'VERSION')) {
        $source = Join-NativePath -Parts @($BinDir, $name)
        $backup = Get-BackupPath -Path $source
        $legacyName = Get-LegacyBackupName -BinaryName $name
        if ($legacyName) {
            $legacyPath = Join-NativePath -Parts @($BinDir, $legacyName)
            if (Test-Path -LiteralPath $legacyPath -PathType Leaf) { Remove-Item -LiteralPath $legacyPath -Force -ErrorAction SilentlyContinue }
        }
        if (Test-Path -LiteralPath $source -PathType Leaf) {
            try {
                Copy-Item -LiteralPath $source -Destination $backup -Force -ErrorAction Stop
            } catch {
                Fail 7 ("cannot back up {0}: {1}" -f $source, $_.Exception.Message)
            }
            $count++
        } else {
            if (Test-Path -LiteralPath $backup -PathType Leaf) { Remove-Item -LiteralPath $backup -Force -ErrorAction SilentlyContinue }
        }
    }
    return $count
}

function Restore-BackupBinaries {
    param([string]$BinDir)
    $count = 0
    foreach ($name in @('pmpd.exe', 'pmp.exe', 'pmp-admin.exe')) {
        $source = Get-ExistingBackupPath -BinDir $BinDir -BinaryName $name
        if ($source) {
            $dest = Join-NativePath -Parts @($BinDir, $name)
            try {
                Copy-Item -LiteralPath $source -Destination $dest -Force -ErrorAction Stop
            } catch {
                Fail 7 ("cannot restore {0} from {1}: {2}" -f $dest, $source, $_.Exception.Message)
            }
            $count++
        }
    }
    $versionBackup = Get-BackupPath -Path (Join-NativePath -Parts @($BinDir, 'VERSION'))
    if (Test-Path -LiteralPath $versionBackup -PathType Leaf) {
        try {
            Copy-Item -LiteralPath $versionBackup -Destination (Join-NativePath -Parts @($BinDir, 'VERSION')) -Force -ErrorAction Stop
            $count++
        } catch {
            Write-Warn ("cannot restore VERSION marker: " + $_.Exception.Message)
        }
    }
    return $count
}

function New-UpgradeSnapshot {
    param($Context, [string]$CurrentVersion)
    $stamp = [DateTime]::UtcNow.ToString('yyyyMMddTHHmmssZ')
    $base = Join-NativePath -Parts @($Context.BackupsDir, $stamp)
    $dir = $base
    $suffix = 1
    while (Test-Path -LiteralPath $dir) {
        $suffix++
        $dir = $base + '-' + $suffix
    }
    try {
        [void](New-Item -ItemType Directory -Force -Path $dir -ErrorAction Stop)
    } catch {
        Fail 7 ("cannot create upgrade snapshot {0}: {1}" -f $dir, $_.Exception.Message)
    }
    if (Test-Path -LiteralPath $Context.ConfigPath -PathType Leaf) {
        Copy-Item -LiteralPath $Context.ConfigPath -Destination (Join-NativePath -Parts @($dir, 'server_config.yml')) -Force -ErrorAction Stop
    }
    if (-not [string]::IsNullOrEmpty($CurrentVersion)) {
        [System.IO.File]::WriteAllText((Join-NativePath -Parts @($dir, 'VERSION')), ($CurrentVersion + "`n"), [System.Text.UTF8Encoding]::new($false))
    }
    $manifest = @()
    foreach ($name in @('pmpd.exe', 'pmp.exe', 'pmp-admin.exe', 'VERSION')) {
        if (Test-Path -LiteralPath (Join-NativePath -Parts @($Context.BinDir, $name)) -PathType Leaf) { $manifest += $name }
    }
    [System.IO.File]::WriteAllText((Join-NativePath -Parts @($dir, 'binaries.txt')), (($manifest -join "`n") + "`n"), [System.Text.UTF8Encoding]::new($false))
    Write-Info "upgrade snapshot: $dir"
    return $dir
}

function Install-BinaryFile {
    param([string]$Source, [string]$Destination)
    $staged = $Destination + '.new.' + $PID
    try {
        $parent = Split-Path -Parent $Destination
        if ($parent -and -not (Test-Path -LiteralPath $parent)) { [void](New-Item -ItemType Directory -Force -Path $parent -ErrorAction Stop) }
        Copy-Item -LiteralPath $Source -Destination $staged -Force -ErrorAction Stop
        try { Unblock-File -LiteralPath $staged -ErrorAction SilentlyContinue } catch { }
        Move-Item -LiteralPath $staged -Destination $Destination -Force -ErrorAction Stop
    } catch {
        Remove-Item -LiteralPath $staged -Force -ErrorAction SilentlyContinue
        Fail 7 ("cannot install {0}: {1}" -f (Split-Path -Leaf $Destination), $_.Exception.Message)
    }
}

# ---- dry-run plans -----------------------------------------------------

function Show-InstallPlan {
    param($Context, [bool]$ConfigWillBeWritten, [bool]$HasLocalBinary, [bool]$HasLocalClient, [bool]$HasLocalAdmin)
    $assets = Get-ReleaseAssetNames
    $serviceLabel = 'no'
    if ($Context.ServiceEnabled) { $serviceLabel = 'yes' }
    Write-Info ("plan: command=install mode={0} service={1} version={2}" -f $Context.Mode, $serviceLabel, $Context.Version)
    Write-Info ("plan: prefix={0} bin={1} data={2} config={3}" -f $Context.Prefix, $Context.BinDir, $Context.DataDir, $Context.ConfigPath)
    $sources = @()
    if ($HasLocalBinary) { $sources += ('daemon=' + $Context.LocalBinary) } else { $sources += ('daemon=' + $assets.Daemon) }
    if ($HasLocalClient) { $sources += ('client=' + $Context.LocalClient) } else { $sources += ('client=' + $assets.Client) }
    if ($HasLocalAdmin) { $sources += ('admin=' + $Context.LocalAdmin) } else { $sources += ('admin=' + $assets.Admin) }
    Write-Info ("plan: binaries: {0}" -f ($sources -join ', '))
    if ($HasLocalBinary -and $HasLocalClient -and $HasLocalAdmin) {
        Write-Info 'plan: no download required (all local binaries provided)'
    } else {
        Write-Info ("plan: would download missing assets from {0}/{1}/ and verify SHA256SUMS" -f $Context.BaseUrl, $Context.Version)
    }
    if ($ConfigWillBeWritten) {
        Write-Info ("plan: would write config {0}" -f $Context.ConfigPath)
    } else {
        Write-Info ("plan: would keep existing config {0} (use -ForceConfig to replace)" -f $Context.ConfigPath)
    }
    if ($Context.ServiceEnabled) {
        $account = Resolve-EffectiveServiceAccount -Context $Context
        $sid = Resolve-ServiceSid -ServiceAccount $account
        $pipe = Get-OpenUdsPipePath -Sid $sid
        $binaryPath = Get-ServiceBinaryPath -Prefix $Context.Prefix -DataDir $Context.DataDir
        Write-Info ("plan: would register service {0} (startup Automatic, account {1}) with: {2}" -f $Context.ServiceName, $account, $binaryPath)
        Write-Info ("plan: would set machine PMP_SOCKET={0}" -f $pipe)
        $baseUrl = Get-HealthBaseUrlFromParts -Bind $Context.HttpBind -Port $Context.HttpPort
        Write-Info ("plan: would start the service and poll {0}/health/live and /health/ready" -f $baseUrl)
    } else {
        Write-Info ("plan: no service would be registered (mode={0})" -f $Context.Mode)
    }
    if ($Context.NoModifyPath) {
        Write-Info 'plan: would not modify the user PATH (-NoModifyPath)'
    } else {
        Write-Info ("plan: would add {0} to the user PATH" -f $Context.BinDir)
    }
    Write-Info 'plan: dry-run; no changes made'
}

function Show-UpgradePlan {
    param($Context, [string]$InstalledVersion, [bool]$ConfigWillBeWritten)
    $serviceLabel = 'no'
    if ($Context.ServiceEnabled) { $serviceLabel = 'yes' }
    $currentLabel = 'unknown'
    if ($InstalledVersion) { $currentLabel = $InstalledVersion }
    Write-Info ("plan: command=upgrade mode={0} service={1} target={2} current={3}" -f $Context.Mode, $serviceLabel, $Context.Version, $currentLabel)
    Write-Info ("plan: would back up current binaries: {0}" -f (Join-NativePath -Parts @($Context.BinDir, 'pmpd.exe.bak')))
    Write-Info ("plan: would write upgrade snapshot under {0}" -f $Context.BackupsDir)
    if ($ConfigWillBeWritten) {
        Write-Info ("plan: would write config {0}" -f $Context.ConfigPath)
    } else {
        Write-Info ("plan: would keep existing config {0}" -f $Context.ConfigPath)
    }
    if ($Context.ServiceEnabled) {
        Write-Info ("plan: would stop service {0}, install binaries, register/start the service and poll /health/live + /health/ready" -f $Context.ServiceName)
        Write-Info 'plan: would restore *.bak and restart the previous version if startup or health fails'
    } else {
        Write-Info ("plan: would install binaries under {0} without a service" -f $Context.BinDir)
    }
    Write-Info 'plan: dry-run; no changes made'
}

function Show-RollbackPlan {
    param($Context, [string]$CurrentVersion)
    $serviceLabel = 'no'
    if ($Context.ServiceEnabled) { $serviceLabel = 'yes' }
    $currentLabel = 'unknown'
    if ($CurrentVersion) { $currentLabel = $CurrentVersion }
    Write-Info ("plan: command=rollback mode={0} service={1} current={2}" -f $Context.Mode, $serviceLabel, $currentLabel)
    Write-Info ("plan: would restore *.bak binaries and VERSION under {0}" -f $Context.BinDir)
    if ($Context.ServiceEnabled) {
        Write-Info ("plan: would stop service {0}, restore, start the service and poll /health/live + /health/ready" -f $Context.ServiceName)
    }
    Write-Info 'plan: dry-run; no changes made'
}

function Show-UninstallPlan {
    param($Context, [bool]$ServiceExists, [string]$Account)
    $serviceLabel = 'no'
    if ($Context.ServiceEnabled) { $serviceLabel = 'yes' }
    $purgeLabel = 'no'
    if ($Context.Purge) { $purgeLabel = 'yes' }
    Write-Info ("plan: command=uninstall mode={0} service={1} prefix={2} data={3} purge={4}" -f $Context.Mode, $serviceLabel, $Context.Prefix, $Context.DataDir, $purgeLabel)
    if ($Context.ServiceEnabled) {
        if ($ServiceExists) {
            Write-Info ("plan: would stop and delete service {0} (account {1})" -f $Context.ServiceName, $Account)
        } else {
            Write-Info ("plan: service {0} is not installed; nothing to stop or delete" -f $Context.ServiceName)
        }
        $sid = Resolve-ServiceSid -ServiceAccount $Account
        Write-Info ("plan: would remove machine PMP_SOCKET only if it equals {0}" -f (Get-OpenUdsPipePath -Sid $sid))
    }
    Write-Info ("plan: would remove pmpd.exe, pmp.exe, pmp-admin.exe, VERSION and *.bak from {0}" -f $Context.BinDir)
    if ($Context.NoModifyPath) {
        Write-Info 'plan: would leave the user PATH unchanged (-NoModifyPath)'
    } else {
        Write-Info ("plan: would remove {0} from the user PATH" -f $Context.BinDir)
    }
    if ($Context.Purge) {
        Write-Info ("plan: would delete {0} (config, data, plugins, log, backups)" -f $Context.DataDir)
    } else {
        Write-Info ("plan: would keep {0}" -f $Context.DataDir)
    }
    Write-Info 'plan: dry-run; no changes made'
}
# ---- commands ----------------------------------------------------------

function Invoke-Install {
    param($Context)
    $serviceEnabled = $Context.ServiceEnabled
    $configExists = Test-Path -LiteralPath $Context.ConfigPath -PathType Leaf
    $configWillBeWritten = (-not $configExists) -or $Context.ForceConfig
    $dbUrl = $null
    if ($configWillBeWritten) {
        $dbUrl = Resolve-InstallDbUrl -Context $Context -ConfigWillBeWritten $true
    } else {
        $null = Resolve-InstallDbUrl -Context $Context -ConfigWillBeWritten $false
    }
    $hasLocalBinary = -not [string]::IsNullOrWhiteSpace($Context.LocalBinary)
    $hasLocalClient = -not [string]::IsNullOrWhiteSpace($Context.LocalClient)
    $hasLocalAdmin = -not [string]::IsNullOrWhiteSpace($Context.LocalAdmin)
    if ($Context.DryRun) {
        Show-InstallPlan -Context $Context -ConfigWillBeWritten $configWillBeWritten -HasLocalBinary $hasLocalBinary -HasLocalClient $hasLocalClient -HasLocalAdmin $hasLocalAdmin
        return 0
    }
    Initialize-Tls
    $Context.ResolvedVersion = Resolve-OperationVersion -Context $Context
    $versionLabel = $Context.ResolvedVersion
    $daemonPath = Join-NativePath -Parts @($Context.BinDir, 'pmpd.exe')
    if (Test-Path -LiteralPath $daemonPath -PathType Leaf) {
        $backedUp = Backup-InstalledBinaries -BinDir $Context.BinDir
        if ($backedUp -gt 0) { Write-Info 'backed up existing binaries to *.bak (available for rollback)' }
    }
    $stage = $null
    try {
        # Download and verify everything before stopping the running service.
        $stage = Stage-ReleaseArtifacts -Context $Context
        if ($serviceEnabled) {
            if ($null -ne (Get-Service -Name $Context.ServiceName -ErrorAction SilentlyContinue)) {
                Write-Info "stopping existing service $($Context.ServiceName)..."
                Stop-PmpService -Name $Context.ServiceName
            }
        }
        foreach ($dir in @($Context.BinDir, $Context.DataSubDir, $Context.PluginsDir, $Context.LogDir, $Context.BackupsDir)) {
            try {
                if (-not (Test-Path -LiteralPath $dir)) { [void](New-Item -ItemType Directory -Force -Path $dir -ErrorAction Stop) }
            } catch {
                Fail 7 ("cannot create directory {0}: {1}" -f $dir, $_.Exception.Message)
            }
        }
        Install-BinaryFile -Source $stage.Daemon -Destination $daemonPath
        Install-BinaryFile -Source $stage.Client -Destination (Join-NativePath -Parts @($Context.BinDir, 'pmp.exe'))
        Install-BinaryFile -Source $stage.Admin -Destination (Join-NativePath -Parts @($Context.BinDir, 'pmp-admin.exe'))
        $markerPath = Join-NativePath -Parts @($Context.BinDir, 'VERSION')
        try {
            [System.IO.File]::WriteAllText($markerPath, ((Get-VersionMarker -Version $versionLabel) + "`n"), [System.Text.UTF8Encoding]::new($false))
        } catch {
            Fail 7 ("cannot write VERSION marker: " + $_.Exception.Message)
        }
        if ($configWillBeWritten) {
            $configText = Render-ServerConfig -Version $versionLabel -Port $Context.Port -HttpPort $Context.HttpPort -HttpBind $Context.HttpBind -DbUrl $dbUrl -ServerName $Context.ServerName -AdminIds $Context.AdminIds
            [void](Write-ServerConfig -Path $Context.ConfigPath -Content $configText -Force $true -BackupsDir $Context.BackupsDir)
        } else {
            Write-Info "keeping existing config $($Context.ConfigPath) (use -ForceConfig to replace)"
        }
        $baseUrl = Get-HealthBaseUrl -ConfigPath $Context.ConfigPath -FallbackPort $Context.HttpPort -FallbackBind $Context.HttpBind
        if ($serviceEnabled) {
            if (Test-ConfigHttpDisabled -ConfigPath $Context.ConfigPath) {
                Fail 8 ("http_port: 0 in {0} disables /health/*; the installer requires health checks" -f $Context.ConfigPath)
            }
            $account = Resolve-EffectiveServiceAccount -Context $Context
            [void](Set-OpenUdsEnvironment -Account $account)
            $binaryPath = Get-ServiceBinaryPath -Prefix $Context.Prefix -DataDir $Context.DataDir
            Register-PmpService -Name $Context.ServiceName -BinaryPath $binaryPath -DisplayName $script:ServiceDisplayName -Description $script:ServiceDescription -Account $account
            Write-Info "starting service $($Context.ServiceName)..."
            $started = Start-PmpService -Name $Context.ServiceName
            if (-not $started) {
                Show-ServiceDiagnostics -Context $Context
                try { Stop-PmpService -Name $Context.ServiceName -TimeoutSec 10 } catch { }
                Fail 7 ("failed to start service {0}; see diagnostics above and logs in {1}" -f $Context.ServiceName, $Context.LogDir)
            }
            Write-Info "waiting for health endpoints at $baseUrl ..."
            $healthy = Wait-ServiceHealth -BaseUrl $baseUrl -TimeoutSec $script:HealthTimeoutSec
            if (-not $healthy) {
                Show-ServiceDiagnostics -Context $Context
                try { Stop-PmpService -Name $Context.ServiceName -TimeoutSec 10 } catch { }
                Fail 8 ("health checks did not pass within {0}s (service stopped); inspect logs in {1}" -f $script:HealthTimeoutSec, $Context.LogDir)
            }
        } else {
            Write-Info ("service registration skipped (mode={0})" -f $Context.Mode)
        }
        if ($Context.NoModifyPath) {
            Write-Info 'PATH update skipped (-NoModifyPath)'
        } else {
            Add-UserPathEntry -Entry $Context.BinDir
        }
        Write-Info ("installed Phira-mp+ {0} to {1}" -f $versionLabel, $Context.BinDir)
        Write-Info ("config: {0}" -f $Context.ConfigPath)
        Write-Info ("data:   {0}" -f $Context.DataDir)
        $clientPath = Join-NativePath -Parts @($Context.BinDir, 'pmp.exe')
        if ($serviceEnabled) {
            Write-Info ("service {0}: running; health: {1}/health/live and {1}/health/ready" -f $Context.ServiceName, $baseUrl)
            Write-Info ("OpenUDS: machine PMP_SOCKET set; client: {0} status" -f $clientPath)
        } else {
            Write-Info ("start manually: cd `"{0}`"; `"{1}`" --config `"{2}`" --work-dir `"{0}`"" -f $Context.DataDir, $daemonPath, $Context.ConfigPath)
            Write-Info ("client: {0} (PMP_SOCKET is not set in this mode; the client derives the current-user pipe)" -f $clientPath)
        }
        return 0
    } finally {
        if ($null -ne $stage -and $stage.StageDir) {
            Remove-Item -LiteralPath $stage.StageDir -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

function Invoke-Upgrade {
    param($Context)
    $installed = Read-InstalledVersion -BinDir $Context.BinDir
    $daemonPath = Join-NativePath -Parts @($Context.BinDir, 'pmpd.exe')
    if (-not (Test-Path -LiteralPath $daemonPath -PathType Leaf)) {
        Fail 7 ("no existing installation found at {0} (pmpd.exe missing); run install first" -f $Context.BinDir)
    }
    $configExists = Test-Path -LiteralPath $Context.ConfigPath -PathType Leaf
    $configWillBeWritten = (-not $configExists) -or $Context.ForceConfig
    $dbUrl = $null
    if ($configWillBeWritten) {
        $dbUrl = Resolve-InstallDbUrl -Context $Context -ConfigWillBeWritten $true
    } else {
        $null = Resolve-InstallDbUrl -Context $Context -ConfigWillBeWritten $false
    }
    $hasLocalOverride = (-not [string]::IsNullOrWhiteSpace($Context.LocalBinary)) -or
                        (-not [string]::IsNullOrWhiteSpace($Context.LocalClient)) -or
                        (-not [string]::IsNullOrWhiteSpace($Context.LocalAdmin))
    if ($Context.DryRun) {
        Show-UpgradePlan -Context $Context -InstalledVersion $installed -ConfigWillBeWritten $configWillBeWritten
        return 0
    }
    Initialize-Tls
    $Context.ResolvedVersion = Resolve-OperationVersion -Context $Context
    $versionLabel = $Context.ResolvedVersion
    $currentTag = ''
    if ($installed) { $currentTag = 'v' + $installed }
    if (-not $hasLocalOverride -and $installed -and $versionLabel -eq $currentTag) {
        Write-Info ("already at {0}; nothing to do" -f $versionLabel)
        return 0
    }
    $serviceEnabled = $Context.ServiceEnabled
    $oldAccount = $null
    if ($serviceEnabled) { $oldAccount = Resolve-EffectiveServiceAccount -Context $Context }
    # Snapshot config/VERSION and copy current binaries to *.bak before touching
    # the service. Downloads and checksum verification happen while the old
    # version is still running, so a failed download changes nothing.
    $snapshot = New-UpgradeSnapshot -Context $Context -CurrentVersion $installed
    [void](Backup-InstalledBinaries -BinDir $Context.BinDir)
    $stage = Stage-ReleaseArtifacts -Context $Context
    $baseUrl = Get-HealthBaseUrl -ConfigPath $Context.ConfigPath -FallbackPort $Context.HttpPort -FallbackBind $Context.HttpBind
    try {
        if ($serviceEnabled) {
            Write-Info "stopping service $($Context.ServiceName)..."
            Stop-PmpService -Name $Context.ServiceName
        }
        Install-BinaryFile -Source $stage.Daemon -Destination $daemonPath
        Install-BinaryFile -Source $stage.Client -Destination (Join-NativePath -Parts @($Context.BinDir, 'pmp.exe'))
        Install-BinaryFile -Source $stage.Admin -Destination (Join-NativePath -Parts @($Context.BinDir, 'pmp-admin.exe'))
        $markerPath = Join-NativePath -Parts @($Context.BinDir, 'VERSION')
        try {
            [System.IO.File]::WriteAllText($markerPath, ((Get-VersionMarker -Version $versionLabel) + "`n"), [System.Text.UTF8Encoding]::new($false))
        } catch {
            Fail 7 ("cannot write VERSION marker: " + $_.Exception.Message)
        }
        if ($configWillBeWritten) {
            $configText = Render-ServerConfig -Version $versionLabel -Port $Context.Port -HttpPort $Context.HttpPort -HttpBind $Context.HttpBind -DbUrl $dbUrl -ServerName $Context.ServerName -AdminIds $Context.AdminIds
            [void](Write-ServerConfig -Path $Context.ConfigPath -Content $configText -Force $true -BackupsDir $Context.BackupsDir)
        } else {
            Write-Info "keeping existing config $($Context.ConfigPath) (use -ForceConfig to replace)"
        }
        $baseUrl = Get-HealthBaseUrl -ConfigPath $Context.ConfigPath -FallbackPort $Context.HttpPort -FallbackBind $Context.HttpBind
        if ($serviceEnabled) {
            if (Test-ConfigHttpDisabled -ConfigPath $Context.ConfigPath) {
                Fail 8 ("http_port: 0 in {0} disables /health/*; the installer requires health checks" -f $Context.ConfigPath)
            }
            [void](Set-OpenUdsEnvironment -Account $oldAccount)
            $binaryPath = Get-ServiceBinaryPath -Prefix $Context.Prefix -DataDir $Context.DataDir
            Register-PmpService -Name $Context.ServiceName -BinaryPath $binaryPath -DisplayName $script:ServiceDisplayName -Description $script:ServiceDescription -Account $oldAccount
            Write-Info "starting service $($Context.ServiceName)..."
            $started = Start-PmpService -Name $Context.ServiceName
            if (-not $started) {
                Fail 7 ("service {0} failed to start after installing {1}" -f $Context.ServiceName, $versionLabel)
            }
            Write-Info "waiting for health endpoints at $baseUrl ..."
            $healthy = Wait-ServiceHealth -BaseUrl $baseUrl -TimeoutSec $script:HealthTimeoutSec
            if (-not $healthy) {
                Fail 8 ("health checks did not pass within {0}s after installing {1}" -f $script:HealthTimeoutSec, $versionLabel)
            }
        } else {
            Write-Info ("service registration skipped (mode={0})" -f $Context.Mode)
        }
        if ($Context.NoModifyPath) {
            Write-Info 'PATH update skipped (-NoModifyPath)'
        } else {
            Add-UserPathEntry -Entry $Context.BinDir
        }
        if ($installed) { Write-Info ("upgraded {0} -> {1}" -f $installed, $versionLabel) }
        else { Write-Info ("upgraded to {0}" -f $versionLabel) }
        Write-Info ("backup binaries: {0}" -f (Get-BackupPath -Path $daemonPath))
        return 0
    } catch {
        $info = Get-FailureInfo -Exception $_.Exception
        $code = 7
        $message = [string]$_.Exception.Message
        if ($info.IsFailure) { $code = $info.Code; $message = $info.Message }
        Write-Warn ("upgrade to {0} failed: {1}" -f $versionLabel, $message)
        if ($serviceEnabled) { Show-ServiceDiagnostics -Context $Context }
        if ($serviceEnabled) {
            try { Stop-PmpService -Name $Context.ServiceName -TimeoutSec 15 } catch { }
        }
        $restored = 0
        try { $restored = Restore-BackupBinaries -BinDir $Context.BinDir } catch { Write-Warn ("could not restore backup binaries: " + $_.Exception.Message) }
        if ($restored -eq 0) { Write-Warn 'no backup binaries were available to restore' }
        if ($configWillBeWritten -and -not [string]::IsNullOrEmpty($snapshot)) {
            $snapshotConfig = Join-NativePath -Parts @($snapshot, 'server_config.yml')
            if (Test-Path -LiteralPath $snapshotConfig -PathType Leaf) {
                try {
                    Copy-Item -LiteralPath $snapshotConfig -Destination $Context.ConfigPath -Force -ErrorAction Stop
                    Write-Warn ("restored previous server_config.yml from {0}" -f $snapshot)
                } catch {
                    Write-Warn ("could not restore previous server_config.yml: " + $_.Exception.Message)
                }
            }
        }
        $healthyAfter = $false
        if ($serviceEnabled) {
            try {
                if ($null -eq (Get-Service -Name $Context.ServiceName -ErrorAction SilentlyContinue)) {
                    $binaryPath = Get-ServiceBinaryPath -Prefix $Context.Prefix -DataDir $Context.DataDir
                    Register-PmpService -Name $Context.ServiceName -BinaryPath $binaryPath -DisplayName $script:ServiceDisplayName -Description $script:ServiceDescription -Account $oldAccount
                }
                [void](Set-OpenUdsEnvironment -Account $oldAccount)
                $rollbackUrl = Get-HealthBaseUrl -ConfigPath $Context.ConfigPath -FallbackPort $Context.HttpPort -FallbackBind $Context.HttpBind
                if (Start-PmpService -Name $Context.ServiceName) {
                    $healthyAfter = Wait-ServiceHealth -BaseUrl $rollbackUrl -TimeoutSec 45
                }
            } catch {
                Write-Warn ("rollback restart failed: " + $_.Exception.Message)
            }
        } else {
            $healthyAfter = $true
        }
        $previousLabel = 'the previous version'
        if ($installed) { $previousLabel = $installed }
        if ($healthyAfter) {
            Write-Warn ("rolled back to {0}; service is healthy" -f $previousLabel)
        } else {
            Write-Warn 'previous binaries were restored but the service did not become healthy; inspect the diagnostics above'
        }
        if ($code -eq 8) {
            if ($healthyAfter) { Fail 8 ("upgrade to {0} failed health checks; rolled back to {1}" -f $versionLabel, $previousLabel) }
            Fail 8 ("upgrade to {0} failed health checks; rollback did not restore a healthy service" -f $versionLabel)
        }
        if ($healthyAfter) { Fail $code ("upgrade failed ({0}); rolled back to {1}" -f $message, $previousLabel) }
        Fail $code ("upgrade failed ({0}); previous binaries restored but the service did not become healthy" -f $message)
    } finally {
        if ($null -ne $stage -and $stage.StageDir) {
            Remove-Item -LiteralPath $stage.StageDir -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

function Invoke-Rollback {
    param($Context)
    $installed = Read-InstalledVersion -BinDir $Context.BinDir
    $backup = Get-ExistingBackupPath -BinDir $Context.BinDir -BinaryName 'pmpd.exe'
    if ($null -eq $backup) {
        Fail 7 ("no backup binary found in {0} (expected pmpd.exe.bak); run upgrade first" -f $Context.BinDir)
    }
    if ($Context.DryRun) {
        Show-RollbackPlan -Context $Context -CurrentVersion $installed
        return 0
    }
    $serviceEnabled = $Context.ServiceEnabled
    $account = $null
    if ($serviceEnabled) { $account = Resolve-EffectiveServiceAccount -Context $Context }
    if ($serviceEnabled) {
        Write-Info "stopping service $($Context.ServiceName)..."
        Stop-PmpService -Name $Context.ServiceName
    }
    $restored = Restore-BackupBinaries -BinDir $Context.BinDir
    if ($restored -eq 0) { Fail 7 ("no backup binaries were restored from {0}" -f $Context.BinDir) }
    Write-Info ("restored {0} backup file(s) from *.bak" -f $restored)
    $rolled = Read-InstalledVersion -BinDir $Context.BinDir
    if ($serviceEnabled) {
        if ($null -eq (Get-Service -Name $Context.ServiceName -ErrorAction SilentlyContinue)) {
            $binaryPath = Get-ServiceBinaryPath -Prefix $Context.Prefix -DataDir $Context.DataDir
            Register-PmpService -Name $Context.ServiceName -BinaryPath $binaryPath -DisplayName $script:ServiceDisplayName -Description $script:ServiceDescription -Account $account
        }
        [void](Set-OpenUdsEnvironment -Account $account)
        Write-Info "starting service $($Context.ServiceName)..."
        $started = Start-PmpService -Name $Context.ServiceName
        if (-not $started) {
            Show-ServiceDiagnostics -Context $Context
            Fail 7 ("service {0} failed to start after rollback" -f $Context.ServiceName)
        }
        $baseUrl = Get-HealthBaseUrl -ConfigPath $Context.ConfigPath -FallbackPort $Context.HttpPort -FallbackBind $Context.HttpBind
        Write-Info "waiting for health endpoints at $baseUrl ..."
        if (-not (Wait-ServiceHealth -BaseUrl $baseUrl -TimeoutSec $script:HealthTimeoutSec)) {
            Show-ServiceDiagnostics -Context $Context
            Fail 8 'rollback restored the previous binaries but health checks did not pass'
        }
    }
    if ($rolled) { Write-Info ("rolled back to {0}" -f $rolled) }
    else { Write-Info 'rolled back to previous binaries' }
    return 0
}

function Invoke-Uninstall {
    param($Context)
    if ($Context.Purge -and -not $Context.Yes -and -not $Context.DryRun) {
        if ($Context.NonInteractive) {
            Fail 2 ("refusing to purge {0} without -Yes in non-interactive mode" -f $Context.DataDir) -ShowUsage
        }
        $answer = Read-Host ("Delete {0} (config, data, plugins, log, backups) permanently? [y/N]" -f $Context.DataDir)
        if ($answer -notmatch '^(?i)y(es)?$') { Fail 2 'purge cancelled' }
    }
    $serviceEnabled = $Context.ServiceEnabled
    $existingService = $null
    if ($serviceEnabled) {
        $existingService = Get-Service -Name $Context.ServiceName -ErrorAction SilentlyContinue
    }
    $account = $null
    if ($null -ne $existingService) {
        $installedAccount = Get-ServiceLogonAccount -Name $Context.ServiceName
        if (-not [string]::IsNullOrEmpty([string]$installedAccount)) { $account = Get-CanonicalServiceAccount -Account ([string]$installedAccount) }
    }
    if ([string]::IsNullOrEmpty([string]$account)) { $account = Get-CanonicalServiceAccount -Account $Context.ServiceAccount }
    if ($Context.DryRun) {
        Show-UninstallPlan -Context $Context -ServiceExists ([bool]($null -ne $existingService)) -Account $account
        return 0
    }
    if ($serviceEnabled -and $null -ne $existingService) {
        Write-Info "stopping service $($Context.ServiceName)..."
        Stop-PmpService -Name $Context.ServiceName
        Write-Info "removing service $($Context.ServiceName)..."
        Remove-PmpService -Name $Context.ServiceName
    }
    if ($serviceEnabled) {
        [void](Remove-InstalledOpenUdsEnvironment -Account $account)
    }
    $binDir = $Context.BinDir
    if (Test-Path -LiteralPath $binDir -PathType Container) {
        $names = @('pmpd.exe', 'pmp.exe', 'pmp-admin.exe', 'VERSION', 'pmpd.exe.bak', 'pmp.exe.bak', 'pmp-admin.exe.bak', 'VERSION.bak', 'pmpd.bak', 'pmp.bak', 'pmp-admin.bak')
        foreach ($name in $names) {
            $path = Join-NativePath -Parts @($binDir, $name)
            if (Test-Path -LiteralPath $path -PathType Leaf) {
                try {
                    Remove-Item -LiteralPath $path -Force -ErrorAction Stop
                } catch {
                    Fail 7 ("cannot remove {0}: {1}" -f $path, $_.Exception.Message)
                }
            }
        }
        try {
            $left = @(Get-ChildItem -LiteralPath $binDir -Force -ErrorAction SilentlyContinue)
            if ($left.Count -eq 0) { Remove-Item -LiteralPath $binDir -Force -ErrorAction SilentlyContinue }
        } catch { }
    }
    if ($Context.NoModifyPath) {
        Write-Info 'PATH cleanup skipped (-NoModifyPath)'
    } else {
        [void](Remove-UserPathEntry -Entry $binDir)
    }
    if ($Context.Purge) {
        if (Test-Path -LiteralPath $Context.DataDir) {
            try {
                Remove-Item -LiteralPath $Context.DataDir -Recurse -Force -ErrorAction Stop
                Write-Info ("purged {0}" -f $Context.DataDir)
            } catch {
                Fail 7 ("cannot purge {0}: {1}" -f $Context.DataDir, $_.Exception.Message)
            }
        } else {
            Write-Info ("{0} does not exist; nothing to purge" -f $Context.DataDir)
        }
    } else {
        Write-Info ("kept {0} (config, data, plugins, log, backups); use -Purge to delete it" -f $Context.DataDir)
    }
    try {
        if (Test-Path -LiteralPath $Context.Prefix -PathType Container) {
            $left = @(Get-ChildItem -LiteralPath $Context.Prefix -Force -ErrorAction SilentlyContinue)
            if ($left.Count -eq 0) { Remove-Item -LiteralPath $Context.Prefix -Force -ErrorAction SilentlyContinue }
        }
    } catch { }
    Write-Info ("uninstalled Phira-mp+ from {0}" -f $Context.Prefix)
    return 0
}

function Invoke-Doctor {
    param($Context)
    $codes = @()
    $issueCount = 0
    $osName = 'Windows'
    if (-not (Test-IsWindows)) { $osName = [string][System.Environment]::OSVersion.Platform }
    $psVersion = [string]$PSVersionTable.PSVersion
    $serviceLabel = 'no'
    if ($Context.ServiceEnabled) { $serviceLabel = 'yes' }
    Write-Info ("environment: os={0} powershell={1} mode={2} service={3}" -f $osName, $psVersion, $Context.Mode, $serviceLabel)
    Write-Info ("prefix: {0} (bin: {1})" -f $Context.Prefix, $Context.BinDir)
    $marker = Read-InstalledVersion -BinDir $Context.BinDir
    $daemonPath = Join-NativePath -Parts @($Context.BinDir, 'pmpd.exe')
    if (Test-Path -LiteralPath $daemonPath -PathType Leaf) {
        $binaryLabel = 'unknown'
        if ($marker) { $binaryLabel = $marker }
        Write-Info ("binary: {0} at {1}" -f $binaryLabel, $daemonPath)
    } else {
        Write-Warn ("binary missing at {0}" -f $daemonPath)
        $codes += 7
        $issueCount++
    }
    $clientPath = Join-NativePath -Parts @($Context.BinDir, 'pmp.exe')
    if (Test-Path -LiteralPath $clientPath -PathType Leaf) { Write-Info ("client: {0}" -f $clientPath) }
    else { Write-Warn ("client missing at {0} (TUI/CLI unavailable)" -f $clientPath) }
    $adminPath = Join-NativePath -Parts @($Context.BinDir, 'pmp-admin.exe')
    if (Test-Path -LiteralPath $adminPath -PathType Leaf) { Write-Info ("admin tool: {0}" -f $adminPath) }
    else { Write-Warn ("admin tool missing at {0} (backup/restore unavailable)" -f $adminPath) }
    $configOk = Test-Path -LiteralPath $Context.ConfigPath -PathType Leaf
    $dbOk = $false
    if ($configOk) {
        Write-Info ("config: {0}" -f $Context.ConfigPath)
        $dbRaw = Get-ConfigValue -Path $Context.ConfigPath -Key 'database_url'
        if ([string]::IsNullOrWhiteSpace([string]$dbRaw)) {
            Write-Warn ("database_url missing in {0}" -f $Context.ConfigPath)
            $codes += 5
            $issueCount++
        } elseif (([string]$dbRaw).Trim() -notmatch '^postgres(ql)?://[^\s/]+') {
            Write-Warn 'database_url in config is not a PostgreSQL URL'
            $codes += 5
            $issueCount++
        } else {
            $dbOk = $true
            Write-Info ("database_url: " + (Get-SafeDbDescription -Url ([string]$dbRaw)))
        }
    } else {
        Write-Warn ("config missing at {0}" -f $Context.ConfigPath)
        $codes += 5
        $issueCount++
    }
    if ($Context.ServiceEnabled) {
        $svc = Get-Service -Name $Context.ServiceName -ErrorAction SilentlyContinue
        if ($null -ne $svc) {
            if ([string]$svc.Status -eq 'Running') {
                Write-Info ("service: active ({0})" -f $Context.ServiceName)
            } else {
                Write-Warn ("service: {0} ({1})" -f $svc.Status, $Context.ServiceName)
                $codes += 7
                $issueCount++
            }
        } else {
            Write-Warn ("service: not installed ({0})" -f $Context.ServiceName)
            $codes += 7
            $issueCount++
        }
        $account = Resolve-EffectiveServiceAccount -Context $Context
        $expectedPipe = $null
        try { $expectedPipe = Get-OpenUdsPipePath -Sid (Resolve-ServiceSid -ServiceAccount $account) } catch { $expectedPipe = $null }
        if ($null -eq $expectedPipe) {
            Write-Warn ("openuds: cannot determine the expected pipe for service account '{0}'" -f $account)
            $codes += 7
            $issueCount++
        } else {
            $actualSocket = [Environment]::GetEnvironmentVariable('PMP_SOCKET', [EnvironmentVariableTarget]::Machine)
            if ([string]::IsNullOrEmpty($actualSocket)) {
                Write-Warn ("openuds: machine PMP_SOCKET is missing (expected {0})" -f $expectedPipe)
                $codes += 7
                $issueCount++
            } elseif ([string]$actualSocket -ne $expectedPipe) {
                Write-Warn ("openuds: machine PMP_SOCKET differs from expected {0}" -f $expectedPipe)
                $codes += 7
                $issueCount++
            } else {
                Write-Info ("openuds: {0} (machine PMP_SOCKET=set)" -f $expectedPipe)
            }
        }
        if (-not $configOk) {
            Write-Warn 'health: skipped (config missing)'
        } elseif (Test-ConfigHttpDisabled -ConfigPath $Context.ConfigPath) {
            Write-Warn 'health: disabled (http_port: 0 in config)'
            $codes += 8
            $issueCount++
        } else {
            $baseUrl = Get-HealthBaseUrl -ConfigPath $Context.ConfigPath -FallbackPort $Context.HttpPort -FallbackBind $Context.HttpBind
            $live = Invoke-HealthRequest -Uri ($baseUrl + '/health/live') -TimeoutSec 5
            $ready = Invoke-HealthRequest -Uri ($baseUrl + '/health/ready') -TimeoutSec 5
            $liveOk = Get-LiveBodyOk -Result $live
            $readyOk = ($ready.Ok -and (Test-ReadyBody -Body $ready.Body))
            if ($liveOk) {
                Write-Info 'health/live: ok'
            } else {
                $detail = 'not responding'
                if (-not $live.Ok) { $detail = $live.Error }
                elseif (-not $liveOk) { $detail = 'unexpected response body' }
                Write-Warn ("health/live: failed ({0})" -f $detail)
            }
            if ($readyOk) {
                Write-Info 'health/ready: ok'
            } else {
                $detail = 'not responding'
                if (-not $ready.Ok) { $detail = $ready.Error }
                elseif ($ready.StatusCode -eq 503) { $detail = 'service reports not ready (HTTP 503)' }
                elseif (-not $readyOk) { $detail = 'unexpected response body' }
                Write-Warn ("health/ready: failed ({0})" -f $detail)
            }
            if ($liveOk -and $readyOk) {
                Write-Info 'health: live+ready ok'
                if ($dbOk) { Write-Info 'database: reachable (health/ready)' }
            } else {
                Write-Warn 'health: not ready'
                if ($dbOk) { Write-Warn 'database: not verified (health/ready failed)' }
                $codes += 8
                $issueCount++
            }
        }
    } else {
        Write-Info 'service: skipped (no service in this mode)'
        Write-Info 'health: skipped (no service in this mode; start pmpd manually to probe /health/*)'
        if ($dbOk) { Write-Info 'database: not verified (no service; database_url is configured)' }
        Write-Info 'openuds: machine PMP_SOCKET is not managed in this mode (the client derives the current-user pipe)'
    }
    if ($issueCount -eq 0) {
        Write-Info 'doctor: ok'
        return 0
    }
    $code = 8
    if ($codes -contains 5) { $code = 5 }
    elseif ($codes -contains 7) { $code = 7 }
    elseif ($codes -contains 8) { $code = 8 }
    Write-Warn ("doctor: FAILED ({0} issue(s))" -f $issueCount)
    return $code
}

function Invoke-Version {
    param($Context)
    $marker = Read-InstalledVersion -BinDir $Context.BinDir
    if (-not $marker) {
        Fail 7 ("no installation found at {0} (VERSION missing)" -f $Context.BinDir)
    }
    Write-Host $marker
    return 0
}
# ---- entry point -------------------------------------------------------

function Invoke-Main {
    param([string[]]$Arguments)
    $opts = Parse-Arguments -Arguments $Arguments
    if ($opts.Help) {
        Show-Usage
        return 0
    }
    if ($opts.SelfTest) {
        Invoke-SelfTest
        return 0
    }
    $ctx = New-Context -Options $opts
    $mutating = @('install', 'upgrade', 'rollback', 'uninstall')
    if (($mutating -contains $ctx.Command) -and (-not $ctx.UserMode) -and (-not $ctx.DryRun)) {
        Assert-Administrator -Action ("run '{0}' in system mode" -f $ctx.Command)
    }
    switch ($ctx.Command) {
        'install'   { return (Invoke-Install -Context $ctx) }
        'upgrade'   { return (Invoke-Upgrade -Context $ctx) }
        'rollback'  { return (Invoke-Rollback -Context $ctx) }
        'uninstall' { return (Invoke-Uninstall -Context $ctx) }
        'doctor'    { return (Invoke-Doctor -Context $ctx) }
        'version'   { return (Invoke-Version -Context $ctx) }
        default     { Fail 2 ("unknown command: '{0}'" -f $ctx.Command) -ShowUsage }
    }
}

# ---- offline self-test -------------------------------------------------

function Assert-SelfTestEqual {
    param([string]$Label, $Actual, $Expected)
    if ([string]$Actual -cne [string]$Expected) {
        Fail 1 ("self-test failed: {0}: expected '{1}', got '{2}'" -f $Label, $Expected, $Actual)
    }
}

function Assert-SelfTestTrue {
    param([string]$Label, [bool]$Condition)
    if (-not $Condition) {
        Fail 1 ("self-test failed: {0}" -f $Label)
    }
}

function Assert-SelfTestContains {
    param([string]$Label, [string]$Text, [string]$Needle)
    if ($null -eq $Text) { $Text = '' }
    if ($Text.IndexOf($Needle, [System.StringComparison]::Ordinal) -lt 0) {
        Fail 1 ("self-test failed: {0}: missing '{1}'" -f $Label, $Needle)
    }
}

function Assert-SelfTestFails {
    param([int]$Code, [string]$Label, [scriptblock]$Action)
    $caught = $false
    try {
        & $Action | Out-Null
    } catch {
        $info = Get-FailureInfo -Exception $_.Exception
        if ($info.IsFailure) {
            if ($info.Code -ne $Code) {
                Fail 1 ("self-test failed: {0}: exit code {1} (want {2})" -f $Label, $info.Code, $Code)
            }
            $caught = $true
        } else {
            Fail 1 ("self-test failed: {0}: unexpected error: {1}" -f $Label, $info.Message)
        }
    }
    if (-not $caught) {
        Fail 1 ("self-test failed: {0}: did not fail (want exit {1})" -f $Label, $Code)
    }
}

function Get-PowerShellExecutable {
    $exe = $null
    try {
        $proc = Get-Process -Id $PID
        if ($null -ne $proc) { $exe = [string]$proc.Path }
    } catch { $exe = $null }
    if (-not [string]::IsNullOrEmpty($exe) -and (Test-Path -LiteralPath $exe -PathType Leaf)) { return $exe }
    $names = @('powershell.exe', 'pwsh.exe', 'pwsh')
    foreach ($name in $names) {
        $candidate = Join-NativePath -Parts @($PSHOME, $name)
        if (Test-Path -LiteralPath $candidate -PathType Leaf) { return $candidate }
    }
    return $null
}

function Invoke-ChildScript {
    param([string[]]$ChildArguments)
    $exe = Get-PowerShellExecutable
    if ([string]::IsNullOrEmpty($exe)) { return $null }
    $scriptPath = [string]$PSCommandPath
    if ([string]::IsNullOrEmpty($scriptPath) -or -not (Test-Path -LiteralPath $scriptPath -PathType Leaf)) { return $null }
    $childArgList = New-Object System.Collections.Generic.List[string]
    [void]$childArgList.Add('-NoProfile')
    if (Test-IsWindows) {
        [void]$childArgList.Add('-ExecutionPolicy')
        [void]$childArgList.Add('Bypass')
    }
    [void]$childArgList.Add('-File')
    [void]$childArgList.Add($scriptPath)
    foreach ($item in $ChildArguments) { [void]$childArgList.Add([string]$item) }
    $childArgArray = $childArgList.ToArray()
    $previous = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    $output = @()
    $code = 1
    try {
        $output = & $exe @childArgArray 2>&1
        $code = $LASTEXITCODE
    } catch {
        $output = @([string]$_.Exception.Message)
        $code = 1
    } finally {
        $ErrorActionPreference = $previous
    }
    $text = (@($output) | ForEach-Object { [string]$_ }) -join "`n"
    return [pscustomobject]@{ ExitCode = $code; Output = $text }
}

function Invoke-SelfTest {
    $tmp = Join-NativePath -Parts @((Get-TempBasePath), ('pmp-selftest-' + [Guid]::NewGuid().ToString('N')))
    $utf8 = [System.Text.UTF8Encoding]::new($false)
    try {
        [void](New-Item -ItemType Directory -Force -Path $tmp -ErrorAction Stop)

        # ---- asset names and URL construction ----
        $assets = Get-ReleaseAssetNames
        Assert-SelfTestEqual -Label 'daemon asset name' -Actual $assets.Daemon -Expected 'pmpd-windows-x86_64'
        Assert-SelfTestEqual -Label 'client asset name' -Actual $assets.Client -Expected 'pmp-windows-x86_64.exe'
        Assert-SelfTestEqual -Label 'admin asset name' -Actual $assets.Admin -Expected 'pmp-admin-windows-x86_64.exe'
        Assert-SelfTestEqual -Label 'checksums asset name' -Actual $assets.Checksums -Expected 'SHA256SUMS'
        Assert-SelfTestEqual -Label 'installer asset name' -Actual $assets.Installer -Expected 'install.ps1'
        Assert-SelfTestEqual -Label 'daemon release URL' -Actual (Get-ReleaseAssetUrl -BaseUrl $script:DefaultBaseUrl -Version 'v2.0.0' -Asset $assets.Daemon) -Expected 'https://github.com/HyperSynapseNetwork/Phira-mp-plus/releases/download/v2.0.0/pmpd-windows-x86_64'
        Assert-SelfTestEqual -Label 'client release URL' -Actual (Get-ReleaseAssetUrl -BaseUrl ($script:DefaultBaseUrl + '/') -Version 'v2.0.0' -Asset $assets.Client) -Expected 'https://github.com/HyperSynapseNetwork/Phira-mp-plus/releases/download/v2.0.0/pmp-windows-x86_64.exe'
        Assert-SelfTestEqual -Label 'admin release URL' -Actual (Get-ReleaseAssetUrl -BaseUrl 'https://mirror.example/pmp' -Version 'v2.0.0' -Asset $assets.Admin) -Expected 'https://mirror.example/pmp/v2.0.0/pmp-admin-windows-x86_64.exe'
        Assert-SelfTestEqual -Label 'normalized base URL' -Actual (Resolve-ReleaseBaseUrl -BaseUrl 'https://mirror.example/pmp///') -Expected 'https://mirror.example/pmp'
        Assert-SelfTestEqual -Label 'empty base URL uses default' -Actual (Resolve-ReleaseBaseUrl -BaseUrl '') -Expected $script:DefaultBaseUrl
        Assert-SelfTestFails -Code 2 -Label 'http base URL rejected' -Action { Resolve-ReleaseBaseUrl -BaseUrl 'http://mirror.example/pmp' }
        Assert-SelfTestFails -Code 2 -Label 'hostless base URL rejected' -Action { Resolve-ReleaseBaseUrl -BaseUrl 'https://' }
        Assert-VersionTag -Version 'v1.2.3'
        Assert-VersionTag -Version 'v2.0.0-rc.1'
        Assert-SelfTestFails -Code 2 -Label 'version tag without v rejected' -Action { Assert-VersionTag -Version '1.2.3' }
        Assert-SelfTestFails -Code 2 -Label 'path-like version tag rejected' -Action { Assert-VersionTag -Version 'v1.2.3/../evil' }
        Assert-SelfTestFails -Code 2 -Label 'latest is not a concrete tag' -Action { Assert-VersionTag -Version 'latest' }
        Assert-SelfTestEqual -Label 'version marker strips v' -Actual (Get-VersionMarker -Version 'v2.0.0') -Expected '2.0.0'
        Assert-SelfTestEqual -Label 'local version marker' -Actual (Get-VersionMarker -Version 'vlocal') -Expected 'local'

        # ---- SHA256SUMS parsing and verification ----
        $payload = Join-NativePath -Parts @($tmp, 'payload.bin')
        [System.IO.File]::WriteAllText($payload, "pmpd payload`n", $utf8)
        $payloadHash = Get-FileSha256Hex -Path $payload
        $sumsFile = Join-NativePath -Parts @($tmp, 'SHA256SUMS')
        $sumsText = $payloadHash + '  ' + $assets.Daemon + "`n" + $payloadHash.ToUpperInvariant() + ' *' + $assets.Client + "`n"
        [System.IO.File]::WriteAllText($sumsFile, $sumsText, $utf8)
        Assert-SelfTestEqual -Label 'parse SHA256SUMS entry' -Actual (Find-ChecksumEntry -SumsPath $sumsFile -AssetName $assets.Daemon) -Expected $payloadHash
        Assert-SelfTestEqual -Label 'parse SHA256SUMS uppercase and star entry' -Actual (Find-ChecksumEntry -SumsPath $sumsFile -AssetName $assets.Client) -Expected $payloadHash
        Assert-SelfTestEqual -Label 'missing SHA256SUMS entry returns empty' -Actual ([string](Find-ChecksumEntry -SumsPath $sumsFile -AssetName $assets.Admin)) -Expected ''
        Assert-ArtifactChecksum -FilePath $payload -SumsPath $sumsFile -AssetName $assets.Daemon
        Assert-ArtifactChecksum -FilePath $payload -SumsPath $sumsFile -AssetName $assets.Client
        Assert-SelfTestFails -Code 4 -Label 'missing checksum entry rejected' -Action { Assert-ArtifactChecksum -FilePath $payload -SumsPath $sumsFile -AssetName $assets.Admin }
        $tampered = Join-NativePath -Parts @($tmp, 'tampered.bin')
        [System.IO.File]::WriteAllText($tampered, "tampered payload`n", $utf8)
        Assert-SelfTestFails -Code 4 -Label 'checksum mismatch rejected' -Action { Assert-ArtifactChecksum -FilePath $tampered -SumsPath $sumsFile -AssetName $assets.Daemon }
        Assert-SelfTestFails -Code 4 -Label 'missing SHA256SUMS rejected' -Action { Assert-ArtifactChecksum -FilePath $payload -SumsPath (Join-NativePath -Parts @($tmp, 'NOPE-SUMS')) -AssetName $assets.Daemon }

        # ---- config rendering, quoting, no-overwrite, db URL redaction ----
        $cfgVersion = 'v9.9.9'
        $cfgUrl = 'postgres://u:p@127.0.0.1/db'
        $quotedName = 'a "quoted" \ name'
        $cfgText = Render-ServerConfig -Version $cfgVersion -Port 12346 -HttpPort 12347 -HttpBind '127.0.0.1' -DbUrl $cfgUrl -ServerName $quotedName -AdminIds '1, 2'
        Assert-SelfTestContains -Label 'config database_url' -Text $cfgText -Needle 'database_url: "postgres://u:p@127.0.0.1/db"'
        Assert-SelfTestContains -Label 'config port' -Text $cfgText -Needle 'port: 12346'
        Assert-SelfTestContains -Label 'config http_port' -Text $cfgText -Needle 'http_port: 12347'
        Assert-SelfTestContains -Label 'config http_bind_address' -Text $cfgText -Needle 'http_bind_address: "127.0.0.1"'
        Assert-SelfTestContains -Label 'config server_name quoting' -Text $cfgText -Needle 'server_name: "a \"quoted\" \\ name"'
        Assert-SelfTestContains -Label 'config admin ids normalized' -Text $cfgText -Needle 'admin_phira_ids: [1,2]'
        Assert-SelfTestEqual -Label 'yaml quoting helper' -Actual (ConvertTo-YamlQuoted -Value 'a "b" \ c') -Expected '"a \"b\" \\ c"'
        Assert-SelfTestFails -Code 6 -Label 'yaml quoting rejects newline' -Action { ConvertTo-YamlQuoted -Value "a`nb" }
        $cfgFile = Join-NativePath -Parts @($tmp, 'server_config.yml')
        [System.IO.File]::WriteAllText($cfgFile, $cfgText, $utf8)
        Assert-SelfTestEqual -Label 'config read port' -Actual (Get-ConfigValue -Path $cfgFile -Key 'port') -Expected '12346'
        Assert-SelfTestEqual -Label 'config read bind' -Actual (Get-ConfigValue -Path $cfgFile -Key 'http_bind_address') -Expected '127.0.0.1'
        Assert-SelfTestEqual -Label 'config read database_url' -Actual (Get-ConfigValue -Path $cfgFile -Key 'database_url') -Expected $cfgUrl
        Assert-SelfTestEqual -Label 'config read server_name unescaped' -Actual (Get-ConfigValue -Path $cfgFile -Key 'server_name') -Expected $quotedName
        $sentinelConfig = Join-NativePath -Parts @($tmp, 'keep_config.yml')
        [System.IO.File]::WriteAllText($sentinelConfig, "sentinel: true`n", $utf8)
        $wrote = Write-ServerConfig -Path $sentinelConfig -Content $cfgText -Force $false -BackupsDir ''
        Assert-SelfTestEqual -Label 'existing config kept (returns false)' -Actual $wrote -Expected $false
        Assert-SelfTestEqual -Label 'existing config kept (content)' -Actual ([System.IO.File]::ReadAllText($sentinelConfig, $utf8)).Trim() -Expected 'sentinel: true'
        $cfgBackups = Join-NativePath -Parts @($tmp, 'cfg-backups')
        $wrote = Write-ServerConfig -Path $sentinelConfig -Content $cfgText -Force $true -BackupsDir $cfgBackups
        Assert-SelfTestEqual -Label 'forced config written (returns true)' -Actual $wrote -Expected $true
        Assert-SelfTestContains -Label 'forced config content' -Text ([System.IO.File]::ReadAllText($sentinelConfig, $utf8)) -Needle 'database_url: "postgres://u:p@127.0.0.1/db"'
        $cfgBackupFiles = @(Get-ChildItem -LiteralPath $cfgBackups -Filter 'server_config.*.yml' -File -ErrorAction SilentlyContinue)
        Assert-SelfTestTrue -Label 'forced config backup created' -Condition ($cfgBackupFiles.Count -ge 1)
        $cfgBytes = [System.IO.File]::ReadAllBytes($sentinelConfig)
        $hasBom = ($cfgBytes.Length -ge 3 -and $cfgBytes[0] -eq 0xEF -and $cfgBytes[1] -eq 0xBB -and $cfgBytes[2] -eq 0xBF)
        Assert-SelfTestTrue -Label 'config written as UTF-8 without BOM' -Condition (-not $hasBom)
        $leftover = @(Get-ChildItem -LiteralPath $tmp -Filter '*.tmp.*' -File -ErrorAction SilentlyContinue)
        Assert-SelfTestEqual -Label 'no temp config files left behind' -Actual $leftover.Count -Expected 0
        $safe = Get-SafeDbDescription -Url 'postgres://pmpci:s3cret@127.0.0.1:5432/pmp_ci'
        Assert-SelfTestEqual -Label 'safe database description' -Actual $safe -Expected 'configured (postgres://127.0.0.1:5432/pmp_ci)'
        Assert-SelfTestTrue -Label 'safe database description hides credentials' -Condition ($safe.IndexOf('s3cret') -lt 0 -and $safe.IndexOf('pmpci') -lt 0)
        Assert-SelfTestEqual -Label 'db URL accepted' -Actual (Assert-DbUrlValue -Value 'postgres://u:p@h:5432/db' -Source 'self-test') -Expected 'postgres://u:p@h:5432/db'
        Assert-SelfTestFails -Code 5 -Label 'non-postgres db URL rejected' -Action { Assert-DbUrlValue -Value 'mysql://u:p@h/db' -Source 'self-test' }
        Assert-SelfTestFails -Code 5 -Label 'empty db URL rejected' -Action { Assert-DbUrlValue -Value '' -Source 'self-test' }
        $dbFile = Join-NativePath -Parts @($tmp, 'db-url.txt')
        [System.IO.File]::WriteAllText($dbFile, "`n  postgres://fileuser:filepass@127.0.0.2:5432/filedb  `n", $utf8)
        $dbCtx = [pscustomobject]@{ ConfigPath = (Join-NativePath -Parts @($tmp, 'no-such-config.yml')); DbUrl = ''; DbUrlFile = $dbFile }
        Assert-SelfTestEqual -Label 'db URL read from file' -Actual (Resolve-InstallDbUrl -Context $dbCtx -ConfigWillBeWritten $true) -Expected 'postgres://fileuser:filepass@127.0.0.2:5432/filedb'
        Assert-SelfTestEqual -Label 'admin id normalization' -Actual (Normalize-AdminIds -Value '1, 2') -Expected '1,2'
        Assert-SelfTestEqual -Label 'empty admin ids' -Actual (Normalize-AdminIds -Value '') -Expected ''
        Assert-SelfTestFails -Code 2 -Label 'merged admin ids rejected' -Action { Normalize-AdminIds -Value '12 3' }
        Assert-SelfTestFails -Code 2 -Label 'zero admin id rejected' -Action { Normalize-AdminIds -Value '0' }
        $disabledCfg = Join-NativePath -Parts @($tmp, 'disabled-http.yml')
        [System.IO.File]::WriteAllText($disabledCfg, "http_port: 0`n", $utf8)
        Assert-SelfTestTrue -Label 'http_port 0 detected' -Condition (Test-ConfigHttpDisabled -ConfigPath $disabledCfg)
        Assert-SelfTestTrue -Label 'http_port 12347 not disabled' -Condition (-not (Test-ConfigHttpDisabled -ConfigPath $cfgFile))

        # ---- service command line and OpenUDS pipe name ----
        Assert-SelfTestEqual -Label 'service binary path (defaults)' -Actual (Get-ServiceBinaryPath -Prefix 'C:\Program Files\pmpd' -DataDir 'C:\ProgramData\pmpd') -Expected '"C:\Program Files\pmpd\bin\pmpd.exe" --service --config "C:\ProgramData\pmpd\server_config.yml" --work-dir "C:\ProgramData\pmpd"'
        Assert-SelfTestEqual -Label 'service binary path (custom dirs)' -Actual (Get-ServiceBinaryPath -Prefix 'D:\pmp\app' -DataDir 'D:\pmp\data') -Expected '"D:\pmp\app\bin\pmpd.exe" --service --config "D:\pmp\data\server_config.yml" --work-dir "D:\pmp\data"'
        Assert-SelfTestEqual -Label 'LocalSystem SID' -Actual (Resolve-ServiceSid -ServiceAccount 'LocalSystem') -Expected 'S-1-5-18'
        Assert-SelfTestEqual -Label 'SYSTEM alias SID' -Actual (Resolve-ServiceSid -ServiceAccount 'NT AUTHORITY\SYSTEM') -Expected 'S-1-5-18'
        Assert-SelfTestEqual -Label 'NetworkService SID' -Actual (Resolve-ServiceSid -ServiceAccount 'NT AUTHORITY\NetworkService') -Expected 'S-1-5-20'
        Assert-SelfTestEqual -Label 'LocalService SID' -Actual (Resolve-ServiceSid -ServiceAccount 'LocalService') -Expected 'S-1-5-19'
        Assert-SelfTestEqual -Label 'LocalSystem SID hash' -Actual (Get-ShortSidHash -Sid 'S-1-5-18') -Expected '593347bdfcc9'
        Assert-SelfTestEqual -Label 'LocalSystem pipe name' -Actual (Get-OpenUdsPipeName -Sid 'S-1-5-18') -Expected 'pmp-S-1-5-18-593347bdfcc9'
        Assert-SelfTestEqual -Label 'LocalSystem pipe endpoint' -Actual (Get-OpenUdsPipePath -Sid 'S-1-5-18') -Expected '\\.\pipe\pmp-S-1-5-18-593347bdfcc9'
        $sampleSid = 'S-1-5-21-3623811015-3361044348-30300820-1013'
        Assert-SelfTestEqual -Label 'sample SID hash' -Actual (Get-ShortSidHash -Sid $sampleSid) -Expected '72c8a69c4fad'
        Assert-SelfTestEqual -Label 'sample SID pipe name' -Actual (Get-OpenUdsPipeName -Sid $sampleSid) -Expected 'pmp-S-1-5-21-3623811015-3361044348-30300820-1013-72c8a69c4fad'
        Assert-SelfTestEqual -Label 'sample SID pipe deterministic' -Actual (Get-OpenUdsPipeName -Sid $sampleSid) -Expected (Get-OpenUdsPipeName -Sid $sampleSid)
        Assert-SelfTestEqual -Label 'sample SID pipe endpoint' -Actual (Get-OpenUdsPipePath -Sid $sampleSid) -Expected '\\.\pipe\pmp-S-1-5-21-3623811015-3361044348-30300820-1013-72c8a69c4fad'

        # ---- option validation ----
        Assert-SelfTestEqual -Label 'valid game port' -Actual (Assert-PortNumber -Raw '12346' -Label 'game port') -Expected 12346
        Assert-SelfTestFails -Code 2 -Label 'port zero rejected' -Action { Assert-PortNumber -Raw '0' -Label 'game port' }
        Assert-SelfTestFails -Code 2 -Label 'port above 65535 rejected' -Action { Assert-PortNumber -Raw '70000' -Label 'game port' }
        Assert-SelfTestFails -Code 2 -Label 'non-numeric port rejected' -Action { Assert-PortNumber -Raw 'abc' -Label 'game port' }
        Assert-SelfTestEqual -Label 'valid http bind' -Actual (Assert-HttpBind -Bind '127.0.0.1') -Expected '127.0.0.1'
        Assert-SelfTestEqual -Label 'wildcard bind accepted' -Actual (Assert-HttpBind -Bind '0.0.0.0') -Expected '0.0.0.0'
        Assert-SelfTestFails -Code 2 -Label 'URL as http bind rejected' -Action { Assert-HttpBind -Bind 'http://127.0.0.1' }
        Assert-SelfTestFails -Code 2 -Label 'empty http bind rejected' -Action { Assert-HttpBind -Bind '' }
        Assert-SelfTestEqual -Label 'valid service name' -Actual (Assert-ServiceName -Name 'pmpd') -Expected 'pmpd'
        Assert-SelfTestEqual -Label 'service name with dash' -Actual (Assert-ServiceName -Name 'pmp-ci') -Expected 'pmp-ci'
        Assert-SelfTestFails -Code 2 -Label 'service name with slash rejected' -Action { Assert-ServiceName -Name 'bad/name' }
        Assert-SelfTestFails -Code 2 -Label 'empty service name rejected' -Action { Assert-ServiceName -Name '' }
        Assert-SelfTestFails -Code 2 -Label 'unknown command rejected' -Action { Assert-Command -Command 'bogus' }
        foreach ($commandName in @('install', 'upgrade', 'rollback', 'uninstall', 'doctor', 'version')) {
            Assert-Command -Command $commandName
        }
        Assert-SelfTestEqual -Label 'health URL wildcard bind' -Actual (Get-HealthBaseUrlFromParts -Bind '0.0.0.0' -Port 12347) -Expected 'http://127.0.0.1:12347'
        Assert-SelfTestEqual -Label 'health URL IPv6 loopback' -Actual (Get-HealthBaseUrlFromParts -Bind '::1' -Port 12347) -Expected 'http://[::1]:12347'
        Assert-SelfTestEqual -Label 'health URL explicit host' -Actual (Get-HealthBaseUrlFromParts -Bind '10.0.0.5' -Port 22347) -Expected 'http://10.0.0.5:22347'
        $sysDefaults = Get-DefaultPaths -UserMode $false -ProgramFiles 'C:\Program Files' -ProgramData 'C:\ProgramData' -LocalAppData 'C:\Users\me\AppData\Local'
        Assert-SelfTestEqual -Label 'system default prefix' -Actual $sysDefaults.Prefix -Expected 'C:\Program Files\pmpd'
        Assert-SelfTestEqual -Label 'system default data dir' -Actual $sysDefaults.DataDir -Expected 'C:\ProgramData\pmpd'
        $userDefaults = Get-DefaultPaths -UserMode $true -ProgramFiles 'C:\Program Files' -ProgramData 'C:\ProgramData' -LocalAppData 'C:\Users\me\AppData\Local'
        Assert-SelfTestEqual -Label 'user default prefix' -Actual $userDefaults.Prefix -Expected 'C:\Users\me\AppData\Local\Programs\pmpd'
        Assert-SelfTestEqual -Label 'user default data dir' -Actual $userDefaults.DataDir -Expected 'C:\Users\me\AppData\Local\pmpd'
        $parsed = Parse-Arguments -Arguments @('upgrade', '-Version', 'v2.0.0', '-Port', '22346', '-HttpPort', '22347', '-NonInteractive', '-DryRun')
        Assert-SelfTestEqual -Label 'parse command' -Actual $parsed.Command -Expected 'upgrade'
        Assert-SelfTestEqual -Label 'parse version' -Actual $parsed.Version -Expected 'v2.0.0'
        Assert-SelfTestEqual -Label 'parse game port' -Actual $parsed.Port -Expected '22346'
        Assert-SelfTestEqual -Label 'parse http port' -Actual $parsed.HttpPort -Expected '22347'
        Assert-SelfTestTrue -Label 'parse switches' -Condition ($parsed.NonInteractive -and $parsed.DryRun)
        $parsed = Parse-Arguments -Arguments @('-UserMode', '-SelfTest')
        Assert-SelfTestEqual -Label 'parse default command' -Actual $parsed.Command -Expected 'install'
        Assert-SelfTestTrue -Label 'parse self-test switch' -Condition ($parsed.SelfTest -and $parsed.UserMode)
        Assert-SelfTestFails -Code 2 -Label 'unknown option rejected' -Action { Parse-Arguments -Arguments @('install', '--unsupported-option') }
        Assert-SelfTestFails -Code 2 -Label 'missing option value rejected' -Action { Parse-Arguments -Arguments @('-Version') }
        Assert-SelfTestFails -Code 2 -Label 'extra positional argument rejected' -Action { Parse-Arguments -Arguments @('install', 'extra') }

        # ---- PATH helpers ----
        Assert-SelfTestEqual -Label 'PATH merge' -Actual (Merge-PathEntry -CurrentPath 'C:\Windows;C:\Tools' -Entry 'C:\Program Files\pmpd\bin') -Expected 'C:\Windows;C:\Tools;C:\Program Files\pmpd\bin'
        $mergedOnce = Merge-PathEntry -CurrentPath 'C:\Windows;C:\Tools' -Entry 'C:\Program Files\pmpd\bin'
        Assert-SelfTestEqual -Label 'PATH merge idempotent' -Actual (Merge-PathEntry -CurrentPath $mergedOnce -Entry 'C:\Program Files\pmpd\bin') -Expected $mergedOnce
        Assert-SelfTestEqual -Label 'PATH merge case-insensitive' -Actual (Merge-PathEntry -CurrentPath 'C:\Windows;C:\Program Files\pmpd\bin' -Entry 'c:\program files\PMPD\bin\') -Expected 'C:\Windows;C:\Program Files\pmpd\bin'
        Assert-SelfTestEqual -Label 'PATH merge empty current' -Actual (Merge-PathEntry -CurrentPath '' -Entry 'C:\Program Files\pmpd\bin') -Expected 'C:\Program Files\pmpd\bin'
        Assert-SelfTestEqual -Label 'PATH merge with trailing semicolon' -Actual (Merge-PathEntry -CurrentPath 'C:\Windows;' -Entry 'C:\Program Files\pmpd\bin') -Expected 'C:\Windows;C:\Program Files\pmpd\bin'
        Assert-SelfTestEqual -Label 'PATH merge quoted existing entry' -Actual (Merge-PathEntry -CurrentPath 'C:\Windows;"C:\Program Files\pmpd\bin"' -Entry 'C:\Program Files\pmpd\bin') -Expected 'C:\Windows;"C:\Program Files\pmpd\bin"'
        Assert-SelfTestTrue -Label 'PATH entry present' -Condition (Test-PathEntryPresent -CurrentPath 'C:\Windows;C:\Program Files\pmpd\bin;C:\Tools' -Entry 'c:\program files\pmpd\bin\')
        Assert-SelfTestTrue -Label 'PATH entry absent' -Condition (-not (Test-PathEntryPresent -CurrentPath 'C:\Windows;C:\Tools' -Entry 'C:\Program Files\pmpd\bin'))
        Assert-SelfTestEqual -Label 'PATH remove entry' -Actual (Remove-PathEntry -CurrentPath 'C:\Windows;C:\Program Files\pmpd\bin;C:\Tools' -Entry 'C:\Program Files\pmpd\bin') -Expected 'C:\Windows;C:\Tools'
        Assert-SelfTestEqual -Label 'PATH remove case-insensitive' -Actual (Remove-PathEntry -CurrentPath 'C:\Program Files\pmpd\bin;C:\Tools' -Entry 'c:\program files\pmpd\bin\') -Expected 'C:\Tools'
        Assert-SelfTestEqual -Label 'PATH remove absent entry is a no-op' -Actual (Remove-PathEntry -CurrentPath 'C:\Windows;C:\Tools' -Entry 'C:\Program Files\pmpd\bin') -Expected 'C:\Windows;C:\Tools'

        # ---- upgrade backup path logic ----
        Assert-SelfTestEqual -Label 'backup path for binary' -Actual (Get-BackupPath -Path 'C:\pmpd\bin\pmpd.exe') -Expected 'C:\pmpd\bin\pmpd.exe.bak'
        Assert-SelfTestEqual -Label 'backup path for VERSION' -Actual (Get-BackupPath -Path 'C:\pmpd\bin\VERSION') -Expected 'C:\pmpd\bin\VERSION.bak'
        $bkBin = Join-NativePath -Parts @($tmp, 'bk-bin')
        [void](New-Item -ItemType Directory -Force -Path $bkBin)
        [System.IO.File]::WriteAllText((Join-NativePath -Parts @($bkBin, 'pmpd.exe')), 'v1', $utf8)
        [System.IO.File]::WriteAllText((Join-NativePath -Parts @($bkBin, 'pmp.exe')), 'c1', $utf8)
        [System.IO.File]::WriteAllText((Join-NativePath -Parts @($bkBin, 'VERSION')), "1.0.0`n", $utf8)
        $bkCount = Backup-InstalledBinaries -BinDir $bkBin
        Assert-SelfTestEqual -Label 'backup binary count' -Actual $bkCount -Expected 3
        Assert-SelfTestTrue -Label 'backup binary written' -Condition (Test-Path -LiteralPath (Join-NativePath -Parts @($bkBin, 'pmpd.exe.bak')) -PathType Leaf)
        Assert-SelfTestTrue -Label 'backup VERSION written' -Condition (Test-Path -LiteralPath (Join-NativePath -Parts @($bkBin, 'VERSION.bak')) -PathType Leaf)
        Assert-SelfTestEqual -Label 'primary backup lookup' -Actual (Get-ExistingBackupPath -BinDir $bkBin -BinaryName 'pmpd.exe') -Expected (Join-NativePath -Parts @($bkBin, 'pmpd.exe.bak'))
        $legacyBin = Join-NativePath -Parts @($tmp, 'legacy-bin')
        [void](New-Item -ItemType Directory -Force -Path $legacyBin)
        [System.IO.File]::WriteAllText((Join-NativePath -Parts @($legacyBin, 'pmpd.bak')), 'legacy', $utf8)
        Assert-SelfTestEqual -Label 'legacy backup fallback lookup' -Actual (Get-ExistingBackupPath -BinDir $legacyBin -BinaryName 'pmpd.exe') -Expected (Join-NativePath -Parts @($legacyBin, 'pmpd.bak'))
        [System.IO.File]::WriteAllText((Join-NativePath -Parts @($bkBin, 'pmpd.exe')), 'v2', $utf8)
        [System.IO.File]::WriteAllText((Join-NativePath -Parts @($bkBin, 'VERSION')), "2.0.0`n", $utf8)
        $restoreCount = Restore-BackupBinaries -BinDir $bkBin
        Assert-SelfTestEqual -Label 'restore count' -Actual $restoreCount -Expected 3
        Assert-SelfTestEqual -Label 'restored binary content' -Actual ([System.IO.File]::ReadAllText((Join-NativePath -Parts @($bkBin, 'pmpd.exe')), $utf8)) -Expected 'v1'
        Assert-SelfTestEqual -Label 'restored VERSION content' -Actual ([System.IO.File]::ReadAllText((Join-NativePath -Parts @($bkBin, 'VERSION')), $utf8)).Trim() -Expected '1.0.0'

        # ---- child-process CLI behaviour: exit codes and usage on error ----
        $childBogus = Invoke-ChildScript -ChildArguments @('bogus')
        if ($null -ne $childBogus) {
            Assert-SelfTestEqual -Label 'unknown command exit code' -Actual $childBogus.ExitCode -Expected 2
            Assert-SelfTestContains -Label 'unknown command prints usage' -Text $childBogus.Output -Needle 'Usage:'
            $childHelp = Invoke-ChildScript -ChildArguments @('--help')
            Assert-SelfTestEqual -Label 'help exit code' -Actual $childHelp.ExitCode -Expected 0
            Assert-SelfTestContains -Label 'help prints usage' -Text $childHelp.Output -Needle 'Usage:'
            $childBad = Invoke-ChildScript -ChildArguments @('--unsupported-option')
            Assert-SelfTestEqual -Label 'unknown option exit code' -Actual $childBad.ExitCode -Expected 2
            Assert-SelfTestContains -Label 'unknown option prints usage' -Text $childBad.Output -Needle 'Usage:'
            $childPort = Invoke-ChildScript -ChildArguments @('-Port', '0', '-DryRun')
            Assert-SelfTestEqual -Label 'invalid port exit code' -Actual $childPort.ExitCode -Expected 2
            Assert-SelfTestContains -Label 'invalid port prints usage' -Text $childPort.Output -Needle 'Usage:'
            $childMissing = Invoke-ChildScript -ChildArguments @('-Version')
            Assert-SelfTestEqual -Label 'missing option value exit code' -Actual $childMissing.ExitCode -Expected 2
            Assert-SelfTestContains -Label 'missing option value prints usage' -Text $childMissing.Output -Needle 'Usage:'
        }

        # ---- offline lifecycle sandbox (UserMode: no admin, no service, no network) ----
        $fake1 = Join-NativePath -Parts @($tmp, 'fake-pmpd-v1.exe')
        $fake2 = Join-NativePath -Parts @($tmp, 'fake-pmpd-v2.exe')
        $fakeClient = Join-NativePath -Parts @($tmp, 'fake-pmp.exe')
        $fakeAdmin = Join-NativePath -Parts @($tmp, 'fake-pmp-admin.exe')
        [System.IO.File]::WriteAllText($fake1, 'fake-pmpd-v1', $utf8)
        [System.IO.File]::WriteAllText($fake2, 'fake-pmpd-v2', $utf8)
        [System.IO.File]::WriteAllText($fakeClient, 'fake-pmp-client', $utf8)
        [System.IO.File]::WriteAllText($fakeAdmin, 'fake-pmp-admin', $utf8)

        # Dry-run in system mode plans without downloading, creating or needing admin.
        $dryPrefix = Join-NativePath -Parts @($tmp, 'dry-app')
        $dryData = Join-NativePath -Parts @($tmp, 'dry-data')
        $dryRc = Invoke-Main -Arguments @('install', '-DryRun', '-Prefix', $dryPrefix, '-DataDir', $dryData, '-DbUrl', 'postgres://u:p@127.0.0.1/db', '-LocalBinary', $fake1, '-LocalClient', $fakeClient, '-LocalAdmin', $fakeAdmin, '-Version', 'v1.0.0', '-NonInteractive')
        Assert-SelfTestEqual -Label 'system dry-run exit code' -Actual $dryRc -Expected 0
        Assert-SelfTestTrue -Label 'system dry-run creates nothing' -Condition ((-not (Test-Path -LiteralPath $dryPrefix)) -and (-not (Test-Path -LiteralPath $dryData)))

        $sandbox = Join-NativePath -Parts @($tmp, 'sandbox')
        $sbPrefix = Join-NativePath -Parts @($sandbox, 'app')
        $sbData = Join-NativePath -Parts @($sandbox, 'data')
        $sbBin = Join-NativePath -Parts @($sbPrefix, 'bin')
        $sbConfig = Join-NativePath -Parts @($sbData, 'server_config.yml')
        $installArgs = @('install', '-UserMode', '-Prefix', $sbPrefix, '-DataDir', $sbData, '-LocalBinary', $fake1, '-LocalClient', $fakeClient, '-LocalAdmin', $fakeAdmin, '-Version', 'v1.0.0', '-DbUrl', 'postgres://u:p@127.0.0.1/db', '-NonInteractive', '-NoModifyPath')
        $socketBefore = [string][Environment]::GetEnvironmentVariable('PMP_SOCKET', [EnvironmentVariableTarget]::Process)
        $rc = Invoke-Main -Arguments $installArgs
        Assert-SelfTestEqual -Label 'sandbox install exit code' -Actual $rc -Expected 0
        Assert-SelfTestTrue -Label 'sandbox installs pmpd.exe' -Condition (Test-Path -LiteralPath (Join-NativePath -Parts @($sbBin, 'pmpd.exe')) -PathType Leaf)
        Assert-SelfTestTrue -Label 'sandbox installs pmp.exe' -Condition (Test-Path -LiteralPath (Join-NativePath -Parts @($sbBin, 'pmp.exe')) -PathType Leaf)
        Assert-SelfTestTrue -Label 'sandbox installs pmp-admin.exe' -Condition (Test-Path -LiteralPath (Join-NativePath -Parts @($sbBin, 'pmp-admin.exe')) -PathType Leaf)
        Assert-SelfTestEqual -Label 'sandbox VERSION marker' -Actual (Read-InstalledVersion -BinDir $sbBin) -Expected '1.0.0'
        Assert-SelfTestEqual -Label 'sandbox pmpd content' -Actual ([System.IO.File]::ReadAllText((Join-NativePath -Parts @($sbBin, 'pmpd.exe')), $utf8)) -Expected 'fake-pmpd-v1'
        Assert-SelfTestTrue -Label 'sandbox data directories' -Condition ((Test-Path -LiteralPath (Join-NativePath -Parts @($sbData, 'data')) -PathType Container) -and (Test-Path -LiteralPath (Join-NativePath -Parts @($sbData, 'plugins')) -PathType Container) -and (Test-Path -LiteralPath (Join-NativePath -Parts @($sbData, 'log')) -PathType Container) -and (Test-Path -LiteralPath (Join-NativePath -Parts @($sbData, 'backups')) -PathType Container))
        Assert-SelfTestTrue -Label 'sandbox config exists' -Condition (Test-Path -LiteralPath $sbConfig -PathType Leaf)
        Assert-SelfTestContains -Label 'sandbox config database_url' -Text ([System.IO.File]::ReadAllText($sbConfig, $utf8)) -Needle 'database_url: "postgres://u:p@127.0.0.1/db"'
        Assert-SelfTestContains -Label 'sandbox config http_port' -Text ([System.IO.File]::ReadAllText($sbConfig, $utf8)) -Needle 'http_port: 12347'
        Assert-SelfTestContains -Label 'sandbox config http_bind_address' -Text ([System.IO.File]::ReadAllText($sbConfig, $utf8)) -Needle 'http_bind_address: "127.0.0.1"'
        Assert-SelfTestContains -Label 'sandbox config server_name' -Text ([System.IO.File]::ReadAllText($sbConfig, $utf8)) -Needle 'server_name: "Phira-mp+"'
        $socketAfter = [string][Environment]::GetEnvironmentVariable('PMP_SOCKET', [EnvironmentVariableTarget]::Process)
        Assert-SelfTestEqual -Label 'user mode does not set PMP_SOCKET' -Actual $socketAfter -Expected $socketBefore
        Assert-SelfTestTrue -Label 'fresh install leaves no .bak' -Condition (-not (Test-Path -LiteralPath (Join-NativePath -Parts @($sbBin, 'pmpd.exe.bak'))))

        # Re-install is idempotent and must not overwrite the config.
        [System.IO.File]::AppendAllText($sbConfig, "# sentinel-keep`n", $utf8)
        $rc = Invoke-Main -Arguments $installArgs
        Assert-SelfTestEqual -Label 'sandbox re-install exit code' -Actual $rc -Expected 0
        Assert-SelfTestContains -Label 're-install keeps existing config' -Text ([System.IO.File]::ReadAllText($sbConfig, $utf8)) -Needle '# sentinel-keep'
        Assert-SelfTestContains -Label 're-install keeps database_url' -Text ([System.IO.File]::ReadAllText($sbConfig, $utf8)) -Needle 'database_url: "postgres://u:p@127.0.0.1/db"'
        Assert-SelfTestTrue -Label 're-install backs up previous binaries' -Condition (Test-Path -LiteralPath (Join-NativePath -Parts @($sbBin, 'pmpd.exe.bak')) -PathType Leaf)

        # Doctor before upgrade: healthy user-mode install reports ok.
        $rc = Invoke-Main -Arguments @('doctor', '-UserMode', '-Prefix', $sbPrefix, '-DataDir', $sbData)
        Assert-SelfTestEqual -Label 'doctor healthy user install exit code' -Actual $rc -Expected 0

        # Upgrade keeps .bak and a snapshot; rollback restores the old version.
        $upgradeArgs = @('upgrade', '-UserMode', '-Prefix', $sbPrefix, '-DataDir', $sbData, '-LocalBinary', $fake2, '-LocalClient', $fakeClient, '-LocalAdmin', $fakeAdmin, '-Version', 'v2.0.0', '-NonInteractive', '-NoModifyPath')
        $rc = Invoke-Main -Arguments $upgradeArgs
        Assert-SelfTestEqual -Label 'sandbox upgrade exit code' -Actual $rc -Expected 0
        Assert-SelfTestEqual -Label 'sandbox upgrade version' -Actual (Read-InstalledVersion -BinDir $sbBin) -Expected '2.0.0'
        Assert-SelfTestEqual -Label 'sandbox upgrade pmpd content' -Actual ([System.IO.File]::ReadAllText((Join-NativePath -Parts @($sbBin, 'pmpd.exe')), $utf8)) -Expected 'fake-pmpd-v2'
        Assert-SelfTestEqual -Label 'sandbox upgrade backup content' -Actual ([System.IO.File]::ReadAllText((Join-NativePath -Parts @($sbBin, 'pmpd.exe.bak')), $utf8)) -Expected 'fake-pmpd-v1'
        Assert-SelfTestEqual -Label 'sandbox upgrade VERSION backup' -Actual ([System.IO.File]::ReadAllText((Join-NativePath -Parts @($sbBin, 'VERSION.bak')), $utf8)).Trim() -Expected '1.0.0'
        Assert-SelfTestContains -Label 'upgrade keeps existing config' -Text ([System.IO.File]::ReadAllText($sbConfig, $utf8)) -Needle '# sentinel-keep'
        $snapshots = @(Get-ChildItem -LiteralPath (Join-NativePath -Parts @($sbData, 'backups')) -Directory -ErrorAction SilentlyContinue)
        Assert-SelfTestTrue -Label 'upgrade snapshot created' -Condition ($snapshots.Count -ge 1)
        if ($snapshots.Count -ge 1) {
            $snapshotDir = $snapshots[0].FullName
            Assert-SelfTestTrue -Label 'upgrade snapshot has config and VERSION' -Condition ((Test-Path -LiteralPath (Join-NativePath -Parts @($snapshotDir, 'server_config.yml')) -PathType Leaf) -and (Test-Path -LiteralPath (Join-NativePath -Parts @($snapshotDir, 'VERSION')) -PathType Leaf))
            Assert-SelfTestContains -Label 'upgrade snapshot config is pre-upgrade copy' -Text ([System.IO.File]::ReadAllText((Join-NativePath -Parts @($snapshotDir, 'server_config.yml')), $utf8)) -Needle '# sentinel-keep'
        }
        $rc = Invoke-Main -Arguments @('version', '-UserMode', '-Prefix', $sbPrefix, '-DataDir', $sbData)
        Assert-SelfTestEqual -Label 'version command exit code' -Actual $rc -Expected 0
        $rc = Invoke-Main -Arguments @('rollback', '-UserMode', '-Prefix', $sbPrefix, '-DataDir', $sbData, '-NonInteractive', '-NoModifyPath')
        Assert-SelfTestEqual -Label 'sandbox rollback exit code' -Actual $rc -Expected 0
        Assert-SelfTestEqual -Label 'sandbox rollback version' -Actual (Read-InstalledVersion -BinDir $sbBin) -Expected '1.0.0'
        Assert-SelfTestEqual -Label 'sandbox rollback pmpd content' -Actual ([System.IO.File]::ReadAllText((Join-NativePath -Parts @($sbBin, 'pmpd.exe')), $utf8)) -Expected 'fake-pmpd-v1'

        # Doctor fails closed on a config without database_url.
        $brokenPrefix = Join-NativePath -Parts @($tmp, 'broken', 'app')
        $brokenData = Join-NativePath -Parts @($tmp, 'broken', 'data')
        [void](New-Item -ItemType Directory -Force -Path (Join-NativePath -Parts @($brokenPrefix, 'bin')))
        [void](New-Item -ItemType Directory -Force -Path $brokenData)
        [System.IO.File]::WriteAllText((Join-NativePath -Parts @($brokenPrefix, 'bin', 'pmpd.exe')), 'fake', $utf8)
        [System.IO.File]::WriteAllText((Join-NativePath -Parts @($brokenData, 'server_config.yml')), "port: 12346`nhttp_port: 12347`nhttp_bind_address: `"127.0.0.1`"`ndatabase_url: `"`"`nserver_name: `"x`"`n", $utf8)
        $rc = Invoke-Main -Arguments @('doctor', '-UserMode', '-Prefix', $brokenPrefix, '-DataDir', $brokenData)
        Assert-SelfTestEqual -Label 'doctor missing database_url exit code' -Actual $rc -Expected 5

        # Uninstall: dry-run, purge confirmation, keep data, then purge.
        $rc = Invoke-Main -Arguments @('uninstall', '-DryRun', '-UserMode', '-Prefix', $sbPrefix, '-DataDir', $sbData, '-NonInteractive', '-NoModifyPath')
        Assert-SelfTestEqual -Label 'uninstall dry-run exit code' -Actual $rc -Expected 0
        Assert-SelfTestTrue -Label 'uninstall dry-run keeps binaries' -Condition (Test-Path -LiteralPath (Join-NativePath -Parts @($sbBin, 'pmpd.exe')) -PathType Leaf)
        Assert-SelfTestFails -Code 2 -Label 'purge without -Yes rejected' -Action { Invoke-Main -Arguments @('uninstall', '-UserMode', '-Prefix', $sbPrefix, '-DataDir', $sbData, '-Purge', '-NonInteractive', '-NoModifyPath') }
        Assert-SelfTestTrue -Label 'rejected purge keeps binaries' -Condition (Test-Path -LiteralPath (Join-NativePath -Parts @($sbBin, 'pmpd.exe')) -PathType Leaf)
        $rc = Invoke-Main -Arguments @('uninstall', '-UserMode', '-Prefix', $sbPrefix, '-DataDir', $sbData, '-NonInteractive', '-NoModifyPath')
        Assert-SelfTestEqual -Label 'sandbox uninstall exit code' -Actual $rc -Expected 0
        Assert-SelfTestTrue -Label 'uninstall removes binaries' -Condition ((-not (Test-Path -LiteralPath (Join-NativePath -Parts @($sbBin, 'pmpd.exe')))) -and (-not (Test-Path -LiteralPath (Join-NativePath -Parts @($sbBin, 'pmp.exe')))) -and (-not (Test-Path -LiteralPath (Join-NativePath -Parts @($sbBin, 'pmp-admin.exe')))) -and (-not (Test-Path -LiteralPath (Join-NativePath -Parts @($sbBin, 'VERSION')))))
        Assert-SelfTestTrue -Label 'uninstall removes empty bin and prefix dirs' -Condition ((-not (Test-Path -LiteralPath $sbBin)) -and (-not (Test-Path -LiteralPath $sbPrefix)))
        Assert-SelfTestTrue -Label 'uninstall keeps data and config' -Condition ((Test-Path -LiteralPath $sbConfig -PathType Leaf) -and (Test-Path -LiteralPath (Join-NativePath -Parts @($sbData, 'data')) -PathType Container))
        Assert-SelfTestFails -Code 7 -Label 'version after uninstall fails' -Action { Invoke-Main -Arguments @('version', '-UserMode', '-Prefix', $sbPrefix, '-DataDir', $sbData) }
        $rc = Invoke-Main -Arguments @('uninstall', '-UserMode', '-Prefix', $sbPrefix, '-DataDir', $sbData, '-Purge', '-Yes', '-NonInteractive', '-NoModifyPath')
        Assert-SelfTestEqual -Label 'sandbox purge exit code' -Actual $rc -Expected 0
        Assert-SelfTestTrue -Label 'purge removes data dir' -Condition (-not (Test-Path -LiteralPath $sbData))

        Write-Host 'install.ps1 self-test: ok'
    } finally {
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }
}

# ---- top-level entry ---------------------------------------------------

$script:EntryExitCode = 1
try {
    $script:EntryExitCode = [int](Invoke-Main -Arguments @($args))
} catch {
    $info = Get-FailureInfo -Exception $_.Exception
    if ($info.IsFailure) {
        Write-Err $info.Message
        if ($info.ShowUsage) {
            Show-Usage
        } else {
            [Console]::Error.WriteLine("hint: run 'install.ps1 -Help' for usage.")
        }
        exit $info.Code
    }
    Write-Err ("unexpected error: " + $_.Exception.Message)
    [Console]::Error.WriteLine("hint: run 'install.ps1 -Help' for usage.")
    exit 1
}
exit $script:EntryExitCode
