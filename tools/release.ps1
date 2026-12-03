<#
.SYNOPSIS
    Build, sign and publish a Tailpipe release on GitHub.

.DESCRIPTION
    Run from any folder on the PC that holds the release signing key
    (docs/superpowers/specs/2026-12-04-release-updates-design.md):

        .\tools\release.ps1                      # release the version in Cargo.toml
        .\tools\release.ps1 -NotesFile notes.md  # with your own release notes
        .\tools\release.ps1 -DryRun              # build and sign only; publish nothing

    The release gets tailpipe.exe, tailpipe-cli.exe, tailpipe-update.json and its signature.
    Installed copies offer the update once it is published.
#>
[CmdletBinding()]
param(
    [string]$Key = (Join-Path $env:USERPROFILE '.tailpipe-release\signing.key'),
    [string]$NotesFile,
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

# Run a native command; stop when it fails. Only the exit code counts: cargo and git write
# progress to stderr, which Windows PowerShell turns into errors when output is redirected.
function Invoke-Native([string]$What, [scriptblock]$Run) {
    $old = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try { & $Run } finally { $ErrorActionPreference = $old }
    if ($LASTEXITCODE -ne 0) { throw "$What failed (exit code $LASTEXITCODE)" }
}

# Run a native command quietly and tell whether it succeeded (Windows PowerShell turns
# redirected stderr into errors, so relax that here).
function Test-Native([scriptblock]$Run) {
    $old = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try { & $Run *> $null } finally { $ErrorActionPreference = $old }
    return ($LASTEXITCODE -eq 0)
}

$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$match = Select-String -Path (Join-Path $root 'Cargo.toml') -Pattern '^version\s*=\s*"([^"]+)"' | Select-Object -First 1
if (-not $match) { throw 'no version in Cargo.toml' }
$version = $match.Matches[0].Groups[1].Value
$tag = "v$version"
Write-Host "Tailpipe $version" -ForegroundColor Cyan

if (-not (Test-Path $Key)) { throw "signing key not found: $Key" }
if ($NotesFile -and -not (Test-Path $NotesFile)) { throw "notes file not found: $NotesFile" }

if (-not $DryRun) {
    $branch = (git rev-parse --abbrev-ref HEAD).Trim()
    if ($branch -ne 'main') { throw "release from main (now on $branch)" }
    if (git status --porcelain) { throw 'the working tree has changes: commit or stash them first' }
    Invoke-Native 'git fetch' { git fetch --quiet origin main }
    if ((git rev-parse HEAD) -ne (git rev-parse origin/main)) { throw 'main differs from origin/main: push first' }
    if (git tag --list $tag) { throw "tag $tag already exists" }
    $remoteTag = git ls-remote --tags origin "refs/tags/$tag"
    if ($LASTEXITCODE -ne 0) { throw 'cannot reach origin (git ls-remote failed)' }
    if ($remoteTag) { throw "tag $tag already exists on GitHub" }
    if (-not (Get-Command gh -ErrorAction SilentlyContinue)) { throw 'the GitHub CLI (gh) is not installed' }
    if (-not (Test-Native { gh auth status })) { throw 'gh is not logged in (gh auth login)' }
    $commit = (git rev-parse HEAD).Trim()
}

Invoke-Native 'cargo build' { cargo build --release --locked }

$out = Join-Path $root 'target\release-assets'
if (Test-Path $out) { Remove-Item -Recurse -Force $out }
$exes = @('target\release\tailpipe.exe', 'target\release\tailpipe-cli.exe')
Invoke-Native 'release-sign' {
    cargo run --release --locked --example release-sign -- sign --key $Key --version $version --out $out @exes
}
$assets = @('tailpipe.exe', 'tailpipe-cli.exe', 'tailpipe-update.json', 'tailpipe-update.json.sig') |
    ForEach-Object { Join-Path $out $_ }
foreach ($a in $assets) { if (-not (Test-Path $a)) { throw "missing $a" } }

if ($DryRun) {
    Write-Host "Dry run: release files are in $out" -ForegroundColor Yellow
    return
}

# gh creates the tag on GitHub together with the release, at the commit checked above, so a
# failed upload leaves no tag behind (at most a draft release to delete).
$notes = if ($NotesFile) { @('--notes-file', $NotesFile) } else { @('--generate-notes') }
Invoke-Native 'gh release create' {
    gh release create $tag @assets --target $commit --title "Tailpipe $version" @notes
}
Invoke-Native 'git fetch --tags' { git fetch --quiet --tags origin }

# The exe pair in the project root is what gets copied to the other PCs by hand.
Copy-Item $exes -Destination $root -Force
Write-Host "Published https://github.com/clangclan/tailpipe/releases/tag/$tag" -ForegroundColor Green
