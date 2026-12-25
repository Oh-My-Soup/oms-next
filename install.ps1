# oms-next installer for Windows, with the modules, presets and options of install.sh.
# Builds only the core engine and the modules you choose.
#
# Works in Windows PowerShell 5.1 and PowerShell 7. Only ASCII, because 5.1 reads scripts without
# a byte order mark in the code page of the system.

[CmdletBinding()]
param(
    [switch]$Minimal,
    [string]$Modules,
    [string]$Preset,
    [switch]$Release,
    [string]$Prefix,
    [Alias('y', 'Yes')]
    [switch]$NonInteractive,
    [switch]$DryRun,
    [Alias('h')]
    [switch]$Help
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
trap {
    [Console]::Error.WriteLine("error: $_")
    exit 1
}

$ProviderFeatures = @(
    'provider-openai', 'provider-anthropic', 'provider-google', 'provider-bedrock',
    'provider-ollama', 'provider-azure', 'provider-vertex', 'provider-openrouter', 'provider-xai',
    'provider-copilot'
)
$ToolFeatures = @(
    'tool-files', 'tool-edit', 'tool-shell', 'tool-board', 'tool-mcp-bridge', 'tool-lsp',
    'tool-dap', 'tool-re-disasm', 'tool-ssh', 'tool-browser', 'tool-desktop', 'tool-web',
    'tool-git', 'tool-forge', 'tool-ast', 'tool-docs', 'tool-eval', 'tool-interact',
    'async-jobs', 'a2a', 'mesh'
)
$OtherFeatures = @(
    'auth', 'secrets', 'context-discovery', 'memory-mnemopi', 'observer-observational', 'stats',
    'middleware-core', 'middleware-advanced', 'worktree', 'session-ops',
    'frontend-tui', 'frontend-acp', 'frontend-rpc'
)
$AllFeatures = $ProviderFeatures + $ToolFeatures + $OtherFeatures

$Presets = @{
    openai    = 'frontend-tui,provider-openai,tool-files'
    anthropic = 'frontend-tui,provider-anthropic,tool-files,tool-shell'
    google    = 'frontend-tui,provider-google,tool-files'
    local     = 'frontend-tui,provider-ollama,tool-files,tool-board,memory-mnemopi'
    full      = 'full'
}

# Other names for a module, besides `<feature>` and `oms-<feature>`.
$Aliases = @{
    'claude'         = 'provider-anthropic'
    'gemini'         = 'provider-google'
    'grok'           = 'provider-xai'
    'github-copilot' = 'provider-copilot'
    'beads'          = 'tool-board'
    'hashline'       = 'tool-edit'
    'swarm'          = 'mesh'
    'mcp'            = 'tool-mcp-bridge'
    'web-search'     = 'tool-web'
    'fetch'          = 'tool-web'
    'commit'         = 'tool-git'
    'github'         = 'tool-forge'
    'gitlab'         = 'tool-forge'
    'ast-grep'       = 'tool-ast'
    'ast-edit'       = 'tool-ast'
    'markit'         = 'tool-docs'
    'ask'            = 'tool-interact'
    'todo'           = 'tool-interact'
    'notes'          = 'tool-interact'
    'jobs'           = 'async-jobs'
    'wait'           = 'async-jobs'
    'scheduler'      = 'async-jobs'
    'schedule'       = 'async-jobs'
    'heartbeat'      = 'async-jobs'
    'oms/async-jobs' = 'async-jobs'
    'agent2agent'    = 'a2a'
    'wt'             = 'worktree'
    'context'        = 'context-discovery'
    'mnemopi'        = 'memory-mnemopi'
    'observational'  = 'observer-observational'
    'toks'           = 'stats'
    'trace'          = 'stats'
    'middleware'     = 'middleware-core'
    'advisor'        = 'middleware-advanced'
    'autolearn'      = 'middleware-advanced'
    'auto-thinking'  = 'middleware-advanced'
    'vibe'           = 'middleware-advanced'
    'export-html'    = 'session-ops'
    'anonymize'      = 'session-ops'
    'archive'        = 'session-ops'
    'updater'        = 'session-ops'
    'skills'         = 'session-ops'
    'tui'            = 'frontend-tui'
    'acp'            = 'frontend-acp'
    'rpc'            = 'frontend-rpc'
}
foreach ($feature in $ProviderFeatures) {
    $Aliases[$feature.Substring('provider-'.Length)] = $feature
}
foreach ($feature in $ToolFeatures -like 'tool-*') {
    $Aliases[$feature.Substring('tool-'.Length)] = $feature
    $Aliases["oms/$feature"] = $feature
}
foreach ($feature in $AllFeatures) {
    $Aliases[$feature] = $feature
    $Aliases["oms-$feature"] = $feature
}

function Show-Usage {
    Write-Host @'
oms-next installer: pick your own modules

Usage:
  .\install.ps1 [OPTIONS]

Options:
  -Minimal                 Core and terminal UI only
  -Modules <csv>           Modules or Cargo features to compile in
                           (for example "tui,anthropic,files,board,mnemopi")
  -Preset <name>           Use a preset:
                             openai     (tui, provider-openai, tool-files)
                             anthropic  (tui, provider-anthropic, tool-files, tool-shell)
                             google     (tui, provider-google, tool-files)
                             local      (tui, provider-ollama, tool-files, tool-board, memory-mnemopi)
                             full       (all 43 optional modules)
  -Release                 Build an optimized binary (default: fast debug build)
  -Prefix <dir>            Install prefix (default: %LOCALAPPDATA%\Programs\oms-next)
  -NonInteractive, -y      Do not ask questions
  -DryRun                  Print the config path and the Cargo command without installing
  -Help                    Show this text

If PowerShell does not run scripts on this computer:
  powershell -ExecutionPolicy Bypass -File .\install.ps1
'@
}

# The selected features in the order of Cargo, without repetitions.
function Resolve-Features([string]$Csv) {
    $resolved = New-Object 'System.Collections.Generic.SortedSet[string]' ([StringComparer]::Ordinal)
    foreach ($token in $Csv.Split(',')) {
        $name = $token.Trim().ToLowerInvariant()
        $features = switch ($name) {
            '' { @() }
            'none' { @() }
            'off' { @() }
            'all-providers' { $ProviderFeatures }
            'all-tools' { $ToolFeatures }
            { $_ -in 'full', 'all' } { $AllFeatures }
            default {
                if (-not $Aliases.ContainsKey($name)) {
                    throw "unknown module ``$token``. Run ``.\install.ps1 -Help`` or ``oms-next module list`` for valid names."
                }
                $Aliases[$name]
            }
        }
        foreach ($feature in $features) {
            [void]$resolved.Add($feature)
        }
    }
    return , @($resolved)
}

function Read-Line([string]$Message, [string]$Default) {
    $reply = Read-Host "$Message [$Default]"
    if ([string]::IsNullOrWhiteSpace($reply)) { return $Default }
    return $reply.Trim()
}

function Read-YesNo([string]$Message, [bool]$Default) {
    $hint = if ($Default) { 'Y/n' } else { 'y/N' }
    $reply = Read-Host "$Message [$hint]"
    if ([string]::IsNullOrWhiteSpace($reply)) { return $Default }
    return $reply.Trim().ToLowerInvariant() -in 'y', 'yes', '1', 'true'
}

function Read-Selection {
    $picked = @()
    Write-Host ''
    Write-Host 'oms-next installer. The core engine is always built. Pick the modules you want.'
    Write-Host ''
    Write-Host '1) Providers (comma-separated, `none`, or `all-providers`):'
    Write-Host '   openai, anthropic, google, bedrock, ollama, azure, vertex, openrouter, xai, copilot'
    $picked += Read-Line '   Select providers' 'none'

    Write-Host ''
    Write-Host '2) Memory: a small local SQLite memory is always included.'
    if (Read-YesNo '   Enable `mnemopi` memory with ranked recall?' $false) {
        $picked += 'memory-mnemopi'
    }

    Write-Host ''
    Write-Host '3) Observer:'
    if (Read-YesNo '   Enable the `observational` observer?' $false) {
        $picked += 'observer-observational'
    }

    Write-Host ''
    Write-Host '4) Middleware:'
    if (Read-YesNo '   Enable `middleware-core` (mode gates, Shake, TTSR, loop)?' $false) {
        $picked += 'middleware-core'
    }
    if (Read-YesNo '   Enable `middleware-advanced` (auto-thinking, advisor, autolearn, vibe)?' $false) {
        $picked += 'middleware-advanced'
    }

    Write-Host ''
    Write-Host '5) Tools (comma-separated, `none`, or `all-tools`):'
    Write-Host '   files, edit, shell, board, mcp, lsp, dap, re-disasm, ssh, browser, desktop, web,'
    Write-Host '   git, forge, ast, docs, eval, interact, async-jobs, a2a, mesh'
    $picked += Read-Line '   Select tools' 'none'

    Write-Host ''
    Write-Host '6) Auth, secrets, context and operations:'
    if (Read-YesNo '   Enable encrypted `oms-auth` credential store (`auth`)?' $false) {
        $picked += 'auth'
    }
    if (Read-YesNo '   Enable reversible `oms-secrets` obfuscator and vault (`secrets`)?' $false) {
        $picked += 'secrets'
    }
    if (Read-YesNo '   Enable VCS-bounded `oms-context-discovery` (`AGENTS.md`, skills, rules)?' $false) {
        $picked += 'context-discovery'
    }
    if (Read-YesNo '   Enable `oms-worktree` managed Git/CoW worktrees (`worktree`)?' $false) {
        $picked += 'worktree'
    }
    if (Read-YesNo '   Enable `oms-stats` usage rollups, tokenizer and trace (`stats`)?' $false) {
        $picked += 'stats'
    }
    if (Read-YesNo '   Enable `oms-session-ops` import/export-html/anonymize/archive/skills (`session-ops`)?' $false) {
        $picked += 'session-ops'
    }

    Write-Host ''
    Write-Host '7) Frontends:'
    if (Read-YesNo '   Enable the terminal UI (`frontend-tui`)?' $true) {
        $picked += 'frontend-tui'
    }
    if (Read-YesNo '   Enable the ACP server for editors (`frontend-acp`)?' $false) {
        $picked += 'frontend-acp'
    }
    if (Read-YesNo '   Enable the headless JSON-line RPC server (`frontend-rpc`)?' $false) {
        $picked += 'frontend-rpc'
    }

    if (-not $script:Release) {
        Write-Host ''
        Write-Host '8) Build profile:'
        if (Read-YesNo '   Compile an optimized binary? (N = fast debug build)' $false) {
            $script:Release = $true
        }
    }
    return $picked -join ','
}

# The nesting of brackets after $Line, without those in strings and comments.
function Get-BracketDepth([string]$Line, [int]$Depth) {
    $quote = [char]0
    for ($index = 0; $index -lt $Line.Length; $index++) {
        $char = $Line[$index]
        if ($quote -ne [char]0) {
            if ($char -eq '\' -and $quote -eq '"') { $index++ }
            elseif ($char -eq $quote) { $quote = [char]0 }
        }
        elseif ($char -eq '"' -or $char -eq "'") { $quote = $char }
        elseif ($char -eq '#') { break }
        elseif ($char -eq '[') { $Depth++ }
        elseif ($char -eq ']') { $Depth-- }
    }
    return $Depth
}

# The tool rules and the mesh of the old config, so that a new install does not drop them.
function Get-KeptToolRules([string]$Path) {
    $rules = @()
    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) { return , $rules }
    $depth = 0
    $inTable = $false
    $kept = $false
    foreach ($line in [IO.File]::ReadAllLines($Path)) {
        if ($depth -eq 0 -and $line -cmatch '^[ \t]*\[') {
            $inTable = $true
            $kept = $line -cmatch '^[ \t]*(\[\[[ \t]*(language_servers|debug_adapters)[ \t]*\]\]|\[[ \t]*mcp[ \t]*\])'
        }
        elseif ($depth -eq 0 -and -not $inTable) {
            $kept = $line -cmatch '^[ \t]*(data_dir|allow_home|approval_mode|denied_tools|restricted_paths|shell_sandbox|shell_program|ssh_hosts|browser_origins|browser_public_subresources|mesh_listen|mesh_control_plane|mesh_node_name)[ \t]*='
        }
        if ($kept) { $rules += $line }
        $depth = Get-BracketDepth $line $depth
    }
    return , $rules
}

# Fail if a key is in the file twice, which TOML forbids. Tables at the end may repeat keys.
function Assert-UniqueKeys([string[]]$Lines) {
    $seen = @{}
    foreach ($line in $Lines) {
        if ($line -cmatch '^\s*\[') { break }
        if ($line -cmatch '^\s*([A-Za-z0-9_-]+)\s*=') {
            $key = $Matches[1]
            if ($seen.ContainsKey($key)) {
                throw "the new config would have the key ``$key`` twice. The old config ``$ConfigPath`` is unchanged. Remove the key there and run the installer again."
            }
            $seen[$key] = $true
        }
    }
}

function ConvertTo-TomlString([string]$Text) {
    if (-not $Text.Contains("'")) { return "'$Text'" }
    return '"' + $Text.Replace('\', '\\').Replace('"', '\"') + '"'
}

# Cargo reads every repo that Cargo.toml names, also those of modules that are not selected.
function Assert-SiblingRepos {
    $parent = Split-Path -Parent $PSScriptRoot
    $manifest = [IO.File]::ReadAllLines((Join-Path $PSScriptRoot 'Cargo.toml'))
    $names = @($manifest | ForEach-Object {
            if ($_ -cmatch '[{ ]path = "\.\./([^/"]*)') { $Matches[1] }
        } | Sort-Object -Unique)
    $missing = @($names | ForEach-Object {
            $repo = Join-Path $parent $_
            if (-not (Test-Path -LiteralPath $repo -PathType Container)) {
                "  git clone https://github.com/Oh-My-Soup/$_ `"$repo`""
            }
        })
    if ($missing.Count -gt 0) {
        throw "Cargo needs repos that are missing next to this one. The config is unchanged. Get them and run the installer again:`n" + ($missing -join "`n")
    }
}

function Write-Config([string[]]$Lines) {
    $existing = Get-Item -LiteralPath $ConfigPath -Force -ErrorAction SilentlyContinue
    if ($existing -and $existing.LinkType) {
        throw "refusing to write through the link ``$ConfigPath``"
    }
    Assert-UniqueKeys $Lines
    $directory = Split-Path -Parent $ConfigPath
    [void](New-Item -ItemType Directory -Force -Path $directory)
    $temporary = Join-Path $directory ".config.toml.tmp.$PID"
    try {
        # Only this user and the system may read it, from before the content is written.
        [IO.File]::WriteAllText($temporary, '')
        $user = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
        & icacls.exe $temporary /inheritance:r /grant:r "*${user}:F" '*S-1-5-18:F' /q | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "cannot restrict access to ``$temporary``" }
        # Without a byte order mark, which TOML does not allow.
        $utf8 = New-Object System.Text.UTF8Encoding $false
        [IO.File]::WriteAllText($temporary, ($Lines -join "`n") + "`n", $utf8)
        Move-Item -LiteralPath $temporary -Destination $ConfigPath -Force
    }
    finally {
        Remove-Item -LiteralPath $temporary -Force -ErrorAction SilentlyContinue
    }
}

function Find-Cargo {
    $command = Get-Command cargo.exe -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1
    if ($command) { return $command.Path }
    $cargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $HOME '.cargo' }
    $candidate = Join-Path (Join-Path $cargoHome 'bin') 'cargo.exe'
    if (Test-Path -LiteralPath $candidate -PathType Leaf) { return $candidate }
    throw '`cargo` was not found. Install Rust from https://rustup.rs and run .\install.ps1 again.'
}

# The C++ compiler of Visual Studio builds SQLite and links the program.
function Show-MissingCompiler {
    $programFiles = ${env:ProgramFiles(x86)}
    if (-not $programFiles) { return }
    $vswhere = Join-Path $programFiles 'Microsoft Visual Studio\Installer\vswhere.exe'
    $found = $null
    if (Test-Path -LiteralPath $vswhere -PathType Leaf) {
        $found = & $vswhere -products '*' -latest -property installationPath `
            -requiresAny -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 `
            -requires Microsoft.VisualStudio.Component.VC.Tools.ARM64
    }
    if (-not $found) {
        Write-Warning 'The C++ build tools of Visual Studio were not found. If the build fails, install "Desktop development with C++" from https://visualstudio.microsoft.com/visual-cpp-build-tools/.'
    }
}

function Show-MissingBash {
    foreach ($key in 'HKLM:\SOFTWARE\GitForWindows', 'HKCU:\SOFTWARE\GitForWindows') {
        if (Get-ItemProperty -Path $key -Name InstallPath -ErrorAction SilentlyContinue) { return }
    }
    if (Get-Command git.exe -CommandType Application -ErrorAction SilentlyContinue) { return }
    Write-Warning 'Shell commands need Git for Windows, which was not found: https://git-scm.com/download/win. If its bash.exe is in another place, set `shell_program` in the config.'
}

# Rename a program. Tries again for about a second while a virus scanner has it open.
function Move-Program([string]$From, [string]$To) {
    foreach ($delay in 10, 25, 60, 150, 300, 450) {
        try {
            [IO.File]::Move($From, $To)
            return
        }
        catch {
            Start-Sleep -Milliseconds $delay
        }
    }
    [IO.File]::Move($From, $To)
}

# Put $New in the place of $Installed. Windows can only rename a program that is running.
function Install-Program([string]$New, [string]$Installed) {
    [void](New-Item -ItemType Directory -Force -Path (Split-Path -Parent $Installed))
    $replaced = $null
    if (Test-Path -LiteralPath $Installed) {
        # `oms-next` deletes files with these names when it starts.
        $number = 1
        while (Test-Path -LiteralPath "$Installed.old$number") { $number++ }
        $replaced = "$Installed.old$number"
        Move-Program $Installed $replaced
    }
    try {
        Move-Program $New $Installed
    }
    catch {
        if ($replaced) { Move-Program $replaced $Installed }
        throw
    }
    if ($replaced) {
        Remove-Item -LiteralPath $replaced -Force -ErrorAction SilentlyContinue
    }
}

if ($Help) {
    Show-Usage
    return
}
if (-not $env:APPDATA -or -not $env:LOCALAPPDATA) {
    throw 'APPDATA and LOCALAPPDATA must be set. This installer is for Windows. Use ./install.sh on Linux and macOS.'
}
if (-not $Prefix) {
    $Prefix = Join-Path $env:LOCALAPPDATA 'Programs\oms-next'
}
$Prefix = $ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Prefix)
$ConfigPath = Join-Path $env:APPDATA 'oms-next\config.toml'

# Like in install.sh, `none` is a selection too.
$selection = $null
if ($Minimal) { $selection = 'frontend-tui' }
if ($Preset) {
    $selection = $Presets[$Preset.ToLowerInvariant()]
    if (-not $selection) {
        throw "unknown preset ``$Preset`` (expected openai, anthropic, google, local, or full)"
    }
}
if ($PSBoundParameters.ContainsKey('Modules')) { $selection = $Modules }
if ($null -eq $selection) {
    $selection = if ($NonInteractive) { 'frontend-tui' } else { Read-Selection }
}
$features = Resolve-Features $selection
$featuresCsv = $features -join ','

$toolRules = Get-KeptToolRules $ConfigPath
$shellNote = $null
if ($features -contains 'tool-shell') {
    Show-MissingBash
    $isOff = @($toolRules -cmatch '^[ \t]*shell_sandbox[ \t]*=[ \t]*["'']off["'']').Count -gt 0
    if (-not $isOff) {
        $runUnconfined = $false
        if (-not $NonInteractive) {
            Write-Host ''
            Write-Host 'Windows has no sandbox for the commands of the `shell` tool.'
            $runUnconfined = Read-YesNo 'Run them with all your rights? (N = only those that ask for it and that you approve)' $false
        }
        if ($runUnconfined) {
            $toolRules = @('shell_sandbox = "off"') +
                @($toolRules | Where-Object { $_ -cnotmatch '^[ \t]*shell_sandbox[ \t]*=' })
        }
        else {
            $shellNote = 'Windows has no sandbox for shell commands. A command runs only if it asks to run without one and you approve that. To run every command with all your rights, set `shell_sandbox = "off"` in the config.'
        }
    }
}

$memory = if ($features -contains 'memory-mnemopi') { 'mnemopi' } else { 'local' }
$observer = if ($features -contains 'observer-observational') { 'observational' } else { 'off' }
$modulesToml = '[' + (@($features | ForEach-Object { '"' + $_ + '"' }) -join ', ') + ']'
$configLines = @(
    '# oms-next configuration (secret-free: API keys are read from environment variables or ~/.oms/agent/)'
    ''
    "enabled_modules = $modulesToml"
    'thinking_effort = "high"'
    "memory = `"$memory`""
    "observer = `"$observer`""
    'tools = "standard"'
    'mode = "normal"'
    'theme = "dark"'
    'composer_shape = "band"'
    "source_dir = $(ConvertTo-TomlString $PSScriptRoot)"
) + $toolRules

# Cargo cannot overwrite a running program, so it installs to a folder beside it.
$buildRoot = Join-Path $Prefix 'new'
$cargo = Find-Cargo
$cargoArgs = @(
    'install', '--path', $PSScriptRoot, '--no-default-features', '--root', $buildRoot, '--force'
)
if ($featuresCsv) { $cargoArgs += '--features', $featuresCsv }
if (-not $Release) { $cargoArgs += '--debug' }

$selectedLabel = if ($featuresCsv) { $featuresCsv } else { '<core-only>' }
Write-Host ''
Write-Host "==> Resolved module selection: $selectedLabel"
Write-Host "==> Config file: $ConfigPath"
Write-Host '==> Build command:'
Write-Host "    $cargo $($cargoArgs -join ' ')"
Write-Host ''

if ($DryRun) {
    Write-Host '(dry run: the config was not written and Cargo did not run)'
    return
}

Assert-SiblingRepos
Show-MissingCompiler
Write-Config $configLines

$binDir = Join-Path $Prefix 'bin'
$program = Join-Path $binDir 'oms-next.exe'
$oldPath = $env:PATH
# In this folder rustup finds the toolchain that the build needs.
Push-Location -LiteralPath $PSScriptRoot
try {
    # Cargo would advise to add its folder to the search path otherwise.
    $env:PATH = "$oldPath;$(Join-Path $buildRoot 'bin')"
    & $cargo @cargoArgs
    if ($LASTEXITCODE -ne 0) { throw "``cargo install`` failed with exit code $LASTEXITCODE" }
}
finally {
    $env:PATH = $oldPath
    Pop-Location
}
Install-Program (Join-Path (Join-Path $buildRoot 'bin') 'oms-next.exe') $program
Remove-Item -LiteralPath $buildRoot -Recurse -Force -ErrorAction SilentlyContinue

Write-Host @"

Installed oms-next:
    $program
  Selected modules: $selectedLabel
  Saved config    : $ConfigPath

Next steps:
  oms-next              # Open the terminal UI
  oms-next doctor       # Check the sandbox, providers, tools and modules
  oms-next module list  # List all modules
  oms-next init         # Choose modules and a provider again
"@
if ($shellNote) {
    Write-Host ''
    Write-Host "Note: $shellNote"
}

$onPath = @($env:PATH.Split(';') | Where-Object { $_.TrimEnd('\') -eq $binDir }).Count -gt 0
if (-not $onPath) {
    Write-Host ''
    Write-Host "Note: ``$binDir`` is not in your PATH. To add it for new terminals, run:"
    Write-Host "  [Environment]::SetEnvironmentVariable('Path', [Environment]::GetEnvironmentVariable('Path', 'User') + ';$binDir', 'User')"
}
