<#
.SYNOPSIS
Determines the target release version for CI and, if the current manifest version
is already released, automatically bumps the patch version across all manifests,
lockfiles, and CHANGELOG.md, committing and pushing the bump back to main.
#>
[CmdletBinding()]
param(
    [string]$ExplicitVersion = '',
    [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
$repo = (Get-Item -LiteralPath (Join-Path $PSScriptRoot '..\..')).FullName

function Get-TomlPackageVersion([string]$Path, [string]$PkgName) {
    $packages = @((Get-Content -LiteralPath $Path -Raw) -csplit '(?m)^(?=\[)' |
        Where-Object { $_ -cmatch '^(?:\[package\]|\[\[package\]\])\s' -and $_ -cmatch "(?m)^name\s*=\s*`"$([regex]::Escape($PkgName))`"\s*$" })
    if ($packages.Count -ne 1 -or $packages[0] -cnotmatch '(?m)^version\s*=\s*"([^"]+)"\s*$') {
        throw "Expected one $PkgName package with a version in '$Path'."
    }
    $Matches[1]
}

function Set-TomlPackageVersion([string]$Path, [string]$PkgName, [string]$NewVersion) {
    $raw = [IO.File]::ReadAllText($Path)
    $parts = $raw -csplit '(?m)(?=^\[)'
    $found = 0
    for ($i = 0; $i -lt $parts.Count; $i++) {
        if ($parts[$i] -cmatch '^(?:\[package\]|\[\[package\]\])\s' -and
            $parts[$i] -cmatch "(?m)^name\s*=\s*`"$([regex]::Escape($PkgName))`"\s*$") {
            $found++
            $parts[$i] = [regex]::Replace($parts[$i], '(?m)^(\s*version\s*=\s*")([^"]+)("\s*)$', ('${1}' + $NewVersion + '${3}'), 1)
        }
    }
    if ($found -ne 1) {
        throw "Expected exactly one version entry for '$PkgName' in '$Path', found $found."
    }
    [IO.File]::WriteAllText($Path, ($parts -join ''), (New-Object Text.UTF8Encoding($false)))
}

function Set-JsonVersion([string]$Path, [string]$NewVersion) {
    $raw = [IO.File]::ReadAllText($Path)
    $pattern = '("version"\s*:\s*")([^"]+)(")'
    $updated = [regex]::Replace($raw, $pattern, ('${1}' + $NewVersion + '${3}'), 1)
    if ($updated -ceq $raw -and $raw -notmatch ('"version"\s*:\s*"' + [regex]::Escape($NewVersion) + '"')) {
        throw "Failed to update version in '$Path'."
    }
    [IO.File]::WriteAllText($Path, $updated, (New-Object Text.UTF8Encoding($false)))
}

function Parse-SemVer([string]$Value) {
    if ($Value -notmatch '^v?(\d+)\.(\d+)\.(\d+)$') { return $null }
    [PSCustomObject]@{
        Major = [int]$Matches[1]
        Minor = [int]$Matches[2]
        Patch = [int]$Matches[3]
        Text  = "$($Matches[1]).$($Matches[2]).$($Matches[3])"
    }
}

function Compare-SemVer($A, $B) {
    if ($A.Major -ne $B.Major) { return $A.Major.CompareTo($B.Major) }
    if ($A.Minor -ne $B.Minor) { return $A.Minor.CompareTo($B.Minor) }
    return $A.Patch.CompareTo($B.Patch)
}

function Invoke-Git([string[]]$GitArgs) {
    $prev = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    $global:LASTEXITCODE = $null
    try {
        $out = & git -C $repo @GitArgs 2>&1
        if ($LASTEXITCODE -ne 0) {
            throw "git $($GitArgs -join ' ') failed (exit $LASTEXITCODE): $($out -join "`n")"
        }
        return @($out | Where-Object { $_ -is [string] })
    } finally {
        $ErrorActionPreference = $prev
    }
}

function Test-TagOrReleaseExists([string]$Tag) {
    $gitTag = ((Invoke-Git @('tag', '-l', $Tag)) -join "`n").Trim()
    if ($gitTag -ceq $Tag) { return $true }

    if (-not $DryRun -and $env:GH_TOKEN -and (Get-Command gh -ErrorAction SilentlyContinue)) {
        $prev = $ErrorActionPreference
        $ErrorActionPreference = 'Continue'
        $global:LASTEXITCODE = 0
        $ghArgs = @('release', 'view', $Tag)
        if ($env:GITHUB_REPOSITORY) {
            $ghArgs += @('--repo', $env:GITHUB_REPOSITORY)
        }
        & gh @ghArgs *> $null
        $exists = ($LASTEXITCODE -eq 0)
        $global:LASTEXITCODE = 0
        $ErrorActionPreference = $prev
        if ($exists) { return $true }
    }
    return $false
}

$appsCargo = Join-Path $repo 'apps\larp\Cargo.toml'
$rootLock = Join-Path $repo 'Cargo.lock'
$pkgJson = Join-Path $repo 'launcher\package.json'
$tauriCargo = Join-Path $repo 'launcher\src-tauri\Cargo.toml'
$tauriLock = Join-Path $repo 'launcher\src-tauri\Cargo.lock'
$tauriConf = Join-Path $repo 'launcher\src-tauri\tauri.conf.json'
$changelogPath = Join-Path $repo 'CHANGELOG.md'

$current = Get-TomlPackageVersion $tauriCargo 'larp-launcher'
$currentVer = Parse-SemVer $current
if (-not $currentVer) {
    throw "Current version '$current' is not a stable X.Y.Z SemVer."
}

$allVersions = @(
    (Get-TomlPackageVersion $appsCargo 'larp'),
    (Get-TomlPackageVersion $rootLock 'larp'),
    (Get-Content -Raw -LiteralPath $pkgJson | ConvertFrom-Json).version,
    $current,
    (Get-TomlPackageVersion $tauriLock 'larp-launcher'),
    (Get-Content -Raw -LiteralPath $tauriConf | ConvertFrom-Json).version
)
$changelogTop = ([regex]::Match((Get-Content -Raw -LiteralPath $changelogPath), '(?m)^## (\d\S*)')).Groups[1].Value
$versionsAligned = (@($allVersions | Where-Object { $_ -cne $current }).Count -eq 0) -and ($changelogTop -ceq $current)

$rawTags = @(Invoke-Git @('tag', '-l', 'v*') | Where-Object { $_ })
$highest = $currentVer
$previousTag = $null
foreach ($t in $rawTags) {
    $parsed = Parse-SemVer $t
    if (-not $parsed) { continue }
    if ((Compare-SemVer $parsed $highest) -gt 0) {
        $highest = $parsed
    }
    if (-not $previousTag -or (Compare-SemVer $parsed (Parse-SemVer $previousTag)) -gt 0) {
        $previousTag = $t
    }
}

$targetVersion = $null
$needsBump = $false

if ($ExplicitVersion.Trim()) {
    $parsedExplicit = Parse-SemVer $ExplicitVersion.Trim()
    if (-not $parsedExplicit) {
        throw "Invalid explicit version '$ExplicitVersion'. Use X.Y.Z (for example 0.8.3)."
    }
    $targetVersion = $parsedExplicit.Text
    if (Test-TagOrReleaseExists "v$targetVersion") {
        throw "Release or tag v$targetVersion already exists."
    }
    $needsBump = ($targetVersion -cne $current) -or (-not $versionsAligned)
} elseif (Test-TagOrReleaseExists "v$current") {
    $targetVersion = "$($highest.Major).$($highest.Minor).$($highest.Patch + 1)"
    while (Test-TagOrReleaseExists "v$targetVersion") {
        $p = Parse-SemVer $targetVersion
        $targetVersion = "$($p.Major).$($p.Minor).$($p.Patch + 1)"
    }
    $needsBump = $true
} else {
    $targetVersion = $current
    $needsBump = (-not $versionsAligned)
}

$targetTag = "v$targetVersion"
Write-Host "Current manifest version: $current | Target release: $targetTag | Bump required: $needsBump"

if ($needsBump) {
    if ($DryRun) {
        Write-Host "[DryRun] Would bump all manifests and CHANGELOG.md to $targetVersion and push commit."
    } else {
        Set-TomlPackageVersion $appsCargo 'larp' $targetVersion
        Set-TomlPackageVersion $rootLock 'larp' $targetVersion
        Set-JsonVersion $pkgJson $targetVersion
        Set-TomlPackageVersion $tauriCargo 'larp-launcher' $targetVersion
        Set-TomlPackageVersion $tauriLock 'larp-launcher' $targetVersion
        Set-JsonVersion $tauriConf $targetVersion

        $changelogRaw = [IO.File]::ReadAllText($changelogPath)
        $existingTop = ([regex]::Match($changelogRaw, '(?m)^## (\d\S*)')).Groups[1].Value
        if ($existingTop -cne $targetVersion) {
            $range = if ($previousTag) { "$previousTag..HEAD" } else { 'HEAD' }
            $commits = @(Invoke-Git @('log', $range, '--no-merges', '--pretty=format:- %s (%h)') |
                Where-Object { $_ -and $_ -notmatch '^-\s+chore\(release\):' })
            if (-not $commits.Count) {
                $commits = @('- Source code update release.')
            }
            $nl = if ($changelogRaw.Contains("`r`n")) { "`r`n" } else { "`n" }
            $entry = @(
                "## $targetVersion - Automated release",
                "",
                "Automated VODKA REVIVED release built from ``main``. Existing saves, settings, and directories remain unchanged.",
                ""
            ) + $commits + @("")
            $sectionText = $entry -join $nl
            $updatedChangelog = [regex]::Replace(
                $changelogRaw,
                '(?m)^(# Changelog\r?\n\r?\n)',
                { param($m) $m.Value + $sectionText + $nl },
                1
            )
            if ($updatedChangelog -ceq $changelogRaw) {
                $updatedChangelog = "# Changelog$nl$nl$sectionText$nl$changelogRaw"
            }
            [IO.File]::WriteAllText($changelogPath, $updatedChangelog, (New-Object Text.UTF8Encoding($false)))
        }

        [void](Invoke-Git @('config', 'user.name', 'github-actions[bot]'))
        [void](Invoke-Git @('config', 'user.email', '41898282+github-actions[bot]@users.noreply.github.com'))
        [void](Invoke-Git @('add', 'apps/larp/Cargo.toml', 'Cargo.lock', 'launcher/package.json', 'launcher/src-tauri/Cargo.toml', 'launcher/src-tauri/Cargo.lock', 'launcher/src-tauri/tauri.conf.json', 'CHANGELOG.md'))
        [void](Invoke-Git @('commit', '-m', "chore(release): $targetTag [skip ci] [skip release]"))
        [void](Invoke-Git @('push', 'origin', 'HEAD:main'))
    }
}

if ($env:GITHUB_ENV) {
    $utf8NoBom = New-Object Text.UTF8Encoding($false)
    [IO.File]::AppendAllLines(
        $env:GITHUB_ENV,
        [string[]]@("RELEASE_VERSION=$targetVersion", "RELEASE_TAG=$targetTag"),
        $utf8NoBom
    )
}
Write-Host "Prepared release $targetTag."
$global:LASTEXITCODE = 0
exit 0
