[CmdletBinding()]
param(
    [Parameter(Mandatory)] [ValidateSet('Prepare', 'Publish')] [string] $Mode,
    [Parameter(Mandatory)] [ValidatePattern('^(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$')] [string] $Version,
    [Parameter(Mandatory)] [string] $Tool,
    [Parameter(Mandatory)] [string] $Dist,
    [string] $Notes
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $true
$repo = 'LoonEman1/voxhold-native-rust'
$tag = "v$Version"
$baseUrl = "https://github.com/$repo/releases/download"
$v1ChannelAssets = @('latest.json.sig', 'latest.json')
$v2ChannelAssets = @('latest-v2.json.sig', 'latest-v2.json')
$channelAssets = $v1ChannelAssets + $v2ChannelAssets
$packageAssets = @('VoxHold-portable.zip', 'VoxHold-Setup.exe')
$scratch = New-Item -ItemType Directory -Path (Join-Path $env:RUNNER_TEMP "voxhold-$Mode-$([guid]::NewGuid())")

function Get-Releases {
    gh api "repos/$repo/releases?per_page=100" --paginate --jq '.[] | {id, tag_name, draft, target_commitish, assets}' |
        ForEach-Object { $_ | ConvertFrom-Json }
}

function Assert-ReleaseAssets($Release, [string[]] $Files) {
    foreach ($file in $Files) {
        $name = Split-Path -Leaf $file
        $digest = 'sha256:' + (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash.ToLowerInvariant()
        Assert-AssetDigest $Release $name $digest
    }
}

function Assert-AssetDigest($Release, [string] $Name, [string] $Digest) {
    $remote = $Release.assets | Where-Object name -CEQ $Name
    if (!$remote -or $remote.state -ne 'uploaded' -or $remote.digest -cne $Digest) {
        throw "GitHub asset $($Release.tag_name)/$Name did not match the verified build."
    }
}

function Get-ManifestArchiveNames([string] $Tag) {
    "manifest-$Tag.json.sig", "manifest-$Tag.json"
}

function Get-ManifestV2ArchiveNames([string] $Tag) {
    "manifest-v2-$Tag.json.sig", "manifest-v2-$Tag.json"
}

function Get-ChannelDeltaName([string] $FromVersion, [string] $ToVersion) {
    "VoxHold-delta-$FromVersion-to-$ToVersion.zip"
}

function Get-ChannelPatchV2Name([string] $FromVersion, [string] $ToVersion) {
    "VoxHold-patch-$FromVersion-to-$ToVersion.zip"
}

function Save-Release([string] $Tag, [string] $Directory, [string[]] $Names) {
    $patterns = foreach ($name in $Names) { '--pattern'; $name }
    gh release download $Tag --repo $repo --dir $Directory @patterns
}

function Save-PublishedManifest($Release, [string] $Directory) {
    $names = @(Get-ManifestArchiveNames $Release.tag_name)
    if ($channel -and @($channel.assets | Where-Object name -CIn $names).Count -eq $names.Count) {
        Save-Release beta $Directory $names
        for ($index = 0; $index -lt $names.Count; $index++) {
            Move-Item -LiteralPath (Join-Path $Directory $names[$index]) -Destination (Join-Path $Directory $v1ChannelAssets[$index])
        }
    } else {
        # Releases published before the split carry their own signed pair.
        Save-Release $Release.tag_name $Directory $v1ChannelAssets
    }
}

function Read-SignedRelease([string] $Directory, [string] $Tag, [switch] $RequireBetaDeltas) {
    & $Tool verify --manifest (Join-Path $Directory 'latest.json') --sig (Join-Path $Directory 'latest.json.sig') | Out-Host
    $manifest = Get-Content -LiteralPath (Join-Path $Directory 'latest.json') -Raw | ConvertFrom-Json
    if ($manifest.channel -cne 'beta' -or "v$($manifest.version)" -cne $Tag -or
        $manifest.full.url -cne "$baseUrl/$Tag/VoxHold-portable.zip" -or
        $manifest.setup.url -cne "$baseUrl/$Tag/VoxHold-Setup.exe") {
        throw "The signed manifest does not describe beta release $Tag."
    }
    foreach ($delta in $manifest.deltas) {
        $newName = Get-ChannelDeltaName $delta.from_version $manifest.version
        $legacyUrl = "$baseUrl/$Tag/VoxHold-delta-$($delta.from_version).zip"
        if ($delta.url -cne "$baseUrl/beta/$newName" -and ($RequireBetaDeltas -or $delta.url -cne $legacyUrl)) {
            throw "Unexpected delta URL for $Tag."
        }
    }
    return $manifest
}

function Read-SignedReleaseV2([string] $Directory, [string] $Tag) {
    $v2Path = Join-Path $Directory 'latest-v2.json'
    $v2Sig = Join-Path $Directory 'latest-v2.json.sig'
    & $Tool verify --manifest $v2Path --sig $v2Sig | Out-Host
    $manifest = Get-Content -LiteralPath $v2Path -Raw | ConvertFrom-Json
    if ($manifest.schema -ne 2 -or $manifest.channel -cne 'beta' -or "v$($manifest.version)" -cne $Tag -or
        $manifest.full.url -cne "$baseUrl/$Tag/VoxHold-portable.zip" -or
        $manifest.setup.url -cne "$baseUrl/$Tag/VoxHold-Setup.exe") {
        throw "The signed v2 manifest does not describe beta release $Tag."
    }
    foreach ($delta in $manifest.deltas) {
        $patchName = Get-ChannelPatchV2Name $delta.from_version $manifest.version
        if ($delta.url -cne "$baseUrl/beta/$patchName") {
            throw "Unexpected v2 patch URL for $Tag."
        }
    }
    return $manifest
}

function Assert-PublishedPackages($Release, $Beta, $Manifest, $ManifestV2) {
    Assert-AssetDigest $Release 'VoxHold-portable.zip' "sha256:$($Manifest.full.sha256)"
    Assert-AssetDigest $Release 'VoxHold-Setup.exe' "sha256:$($Manifest.setup.sha256)"
    foreach ($delta in $Manifest.deltas) {
        if ($delta.url.StartsWith("$baseUrl/beta/", [StringComparison]::Ordinal)) {
            $name = Get-ChannelDeltaName $delta.from_version $Manifest.version
            Assert-AssetDigest $Beta $name "sha256:$($delta.sha256)"
        } else {
            Assert-AssetDigest $Release "VoxHold-delta-$($delta.from_version).zip" "sha256:$($delta.sha256)"
        }
    }
    if ($ManifestV2) {
        foreach ($delta in $ManifestV2.deltas) {
            $name = Get-ChannelPatchV2Name $delta.from_version $ManifestV2.version
            Assert-AssetDigest $Beta $name "sha256:$($delta.sha256)"
        }
    }
}

$releases = @(Get-Releases)
$channel = $releases | Where-Object tag_name -CEQ 'beta'
$published = @($releases | Where-Object { !$_.draft -and $_.tag_name -cmatch '^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)$' } |
    Sort-Object { [version]$_.tag_name.Substring(1) } -Descending)
if ($published.Count -gt 0 -and [version]$published[0].tag_name.Substring(1) -gt [version]$Version) {
    throw "Refusing to replace $($published[0].tag_name) with the older version $tag."
}

if ($Mode -eq 'Prepare') {
    $previousList = @($published | Where-Object tag_name -CNE $tag | Select-Object -First 4)
    $targetZip = Join-Path $Dist $packageAssets[0]
    for ($idx = 0; $idx -lt $previousList.Count; $idx++) {
        $prev = $previousList[$idx]
        $prevTag = $prev.tag_name
        $prevVer = $prevTag.Substring(1)
        $prevDir = (New-Item -ItemType Directory -Path (Join-Path $scratch.FullName "prev-$prevVer")).FullName
        Save-PublishedManifest $prev $prevDir
        $null = Read-SignedRelease $prevDir $prevTag
        Save-Release $prevTag $prevDir @($packageAssets[0])
        $base = Join-Path $prevDir $packageAssets[0]
        & $Tool verify --manifest (Join-Path $prevDir 'latest.json') `
            --sig (Join-Path $prevDir 'latest.json.sig') --full $base

        # Schema-1 delta is kept for the immediate previous release (<= 0.3.0 compatibility).
        if ($idx -eq 0) {
            $delta = Join-Path $Dist (Get-ChannelDeltaName $prevVer $Version)
            $PSNativeCommandUseErrorActionPreference = $false
            & $Tool delta --base $base --target $targetZip --out $delta
            if ($LASTEXITCODE -ne 0) {
                Write-Warning "Using only the full package for schema-1 delta from $prevTag."
                if (Test-Path -LiteralPath $delta -PathType Leaf) { Remove-Item -LiteralPath $delta }
            }
            $PSNativeCommandUseErrorActionPreference = $true
        }

        # Schema-2 VXZS per-file patch bundles for the last 4 releases (N-1..N-4).
        $patchV2 = Join-Path $Dist (Get-ChannelPatchV2Name $prevVer $Version)
        $PSNativeCommandUseErrorActionPreference = $false
        & $Tool delta-v2 --base $base --target $targetZip --out $patchV2
        if ($LASTEXITCODE -ne 0) {
            Write-Warning "Skipping v2 patch from $prevTag (not smaller than target)."
            if (Test-Path -LiteralPath $patchV2 -PathType Leaf) { Remove-Item -LiteralPath $patchV2 }
        }
        $PSNativeCommandUseErrorActionPreference = $true
    }
    exit 0
}

$commit = git rev-parse HEAD
$release = $releases | Where-Object tag_name -CEQ $tag
$newRelease = !$release -or $release.draft
$manifestV2 = $null
if ($newRelease) {
    if ((git tag --list $tag) -and (git rev-list -n 1 "refs/tags/$tag") -cne $commit) {
        throw "$tag points to a different commit. Increase the version to publish a new build."
    }
    if ($release -and $release.target_commitish -cne $commit) {
        throw "Draft $tag was built from a different commit."
    }
    $signedDir = $Dist
    $manifest = Read-SignedRelease $signedDir $tag -RequireBetaDeltas
    $manifestV2 = Read-SignedReleaseV2 $signedDir $tag
} else {
    # A retry may find the version already public. Keep its original signed bytes.
    $signedDir = (New-Item -ItemType Directory -Path (Join-Path $scratch.FullName 'published')).FullName
    Save-PublishedManifest $release $signedDir
    $manifest = Read-SignedRelease $signedDir $tag
    $v2Names = @(Get-ManifestV2ArchiveNames $tag)
    if ($channel -and @($channel.assets | Where-Object name -CIn $v2Names).Count -eq $v2Names.Count) {
        Save-Release beta $signedDir $v2Names
        for ($index = 0; $index -lt $v2Names.Count; $index++) {
            Move-Item -LiteralPath (Join-Path $signedDir $v2Names[$index]) -Destination (Join-Path $signedDir $v2ChannelAssets[$index])
        }
        $manifestV2 = Read-SignedReleaseV2 $signedDir $tag
    }
    Assert-PublishedPackages $release $channel $manifest $manifestV2
}

$body = "Current Windows beta: [VoxHold $Version](https://github.com/$repo/releases/tag/$tag). Download Setup or portable ZIP there."
if (!$channel) {
    gh release create beta --repo $repo --target $commit --draft --prerelease --title 'VoxHold beta channel' --notes $body
}

if ($newRelease) {
    $archiveNames = @(Get-ManifestArchiveNames $tag)
    $archiveFiles = @(for ($index = 0; $index -lt $archiveNames.Count; $index++) {
        $path = Join-Path $scratch.FullName $archiveNames[$index]
        Copy-Item -LiteralPath (Join-Path $signedDir $v1ChannelAssets[$index]) -Destination $path
        $path
    })
    $archiveV2Names = @(Get-ManifestV2ArchiveNames $tag)
    $archiveV2Files = @(for ($index = 0; $index -lt $archiveV2Names.Count; $index++) {
        $path = Join-Path $scratch.FullName $archiveV2Names[$index]
        Copy-Item -LiteralPath (Join-Path $signedDir $v2ChannelAssets[$index]) -Destination $path
        $path
    })
    $deltaFiles = @(foreach ($delta in $manifest.deltas) {
        Join-Path $Dist (Get-ChannelDeltaName $delta.from_version $Version)
    })
    $patchV2Files = @(foreach ($delta in $manifestV2.deltas) {
        Join-Path $Dist (Get-ChannelPatchV2Name $delta.from_version $Version)
    })
    $betaFiles = $archiveFiles + $archiveV2Files + $deltaFiles + $patchV2Files
    gh release upload beta @betaFiles --repo $repo --clobber

    if (!$release) {
        gh release create $tag --repo $repo --target $commit --draft --prerelease --title "VoxHold $Version" --notes-file $Notes
    } else {
        foreach ($asset in $release.assets | Where-Object { $_.name -CIn $channelAssets -or $_.name -clike 'VoxHold-delta-*.zip' -or $_.name -clike 'VoxHold-patch-*.zip' }) {
            gh release delete-asset $tag $asset.name --repo $repo --yes
        }
    }
    $files = $packageAssets | ForEach-Object { Join-Path $Dist $_ }
    gh release upload $tag @files --repo $repo --clobber
    $current = @(Get-Releases)
    $release = $current | Where-Object tag_name -CEQ $tag
    $beta = $current | Where-Object tag_name -CEQ 'beta'
    Assert-ReleaseAssets $beta ($archiveFiles + $archiveV2Files)
    Assert-PublishedPackages $release $beta $manifest $manifestV2
    gh release edit $tag --repo $repo --draft=false

    # Prune obsolete delta/patch/archive assets older than the last 6 releases to stay well below GitHub's 1000-asset cap.
    $keepTags = @($published | Select-Object -First 6 | ForEach-Object { $_.tag_name }) + @($tag)
    $referencedNames = [System.Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
    foreach ($d in $manifest.deltas) { [void]$referencedNames.Add((Get-ChannelDeltaName $d.from_version $Version)) }
    if ($manifestV2) {
        foreach ($d in $manifestV2.deltas) { [void]$referencedNames.Add((Get-ChannelPatchV2Name $d.from_version $Version)) }
    }
    foreach ($asset in $beta.assets) {
        if ($referencedNames.Contains($asset.name)) { continue }
        $obsolete = $false
        if ($asset.name -cmatch '^manifest(?:-v2)?-(v[0-9]+\.[0-9]+\.[0-9]+)\.json(?:\.sig)?$') {
            if ($Matches[1] -CNotIn $keepTags) { $obsolete = $true }
        } elseif ($asset.name -cmatch '^VoxHold-(?:delta|patch)-[0-9]+\.[0-9]+\.[0-9]+-to-([0-9]+\.[0-9]+\.[0-9]+)\.zip$') {
            if ("v$($Matches[1])" -CNotIn $keepTags) { $obsolete = $true }
        }
        if ($obsolete) {
            gh release delete-asset beta $asset.name --repo $repo --yes
        }
    }
}

$previousDir = $null
$presentChannelAssets = @()
if ($channel -and !$channel.draft) {
    $presentChannelAssets = @($channelAssets | Where-Object { $name = $_; $channel.assets | Where-Object name -CEQ $name })
}
if ($presentChannelAssets.Count -gt 0) {
    $previousDir = (New-Item -ItemType Directory -Path (Join-Path $scratch.FullName 'previous-channel')).FullName
    Save-Release beta $previousDir $presentChannelAssets
    $activeAssets = if ($manifestV2) { $channelAssets } else { $v1ChannelAssets }
    $changed = $activeAssets | Where-Object {
        !(Test-Path -LiteralPath (Join-Path $previousDir $_) -PathType Leaf) -or
        (Get-FileHash -LiteralPath (Join-Path $previousDir $_)).Hash -ne (Get-FileHash -LiteralPath (Join-Path $signedDir $_)).Hash
    }
    if (!$changed) {
        Write-Host "$tag is already on the beta channel."
        exit 0
    }
    try {
        if ((Test-Path -LiteralPath (Join-Path $previousDir 'latest.json') -PathType Leaf) -and
            (Test-Path -LiteralPath (Join-Path $previousDir 'latest.json.sig') -PathType Leaf)) {
            & $Tool verify --manifest (Join-Path $previousDir 'latest.json') --sig (Join-Path $previousDir 'latest.json.sig')
        }
    } catch {
        $previousDir = $null
        Write-Warning 'The existing channel files do not form a signed pair and cannot be used for restoration.'
    }
}

$toPublish = if ($manifestV2) { $channelAssets } else { $v1ChannelAssets }
try {
    foreach ($name in $toPublish) {
        gh release upload beta (Join-Path $signedDir $name) --repo $repo --clobber
    }
    $remote = Get-Releases | Where-Object tag_name -CEQ 'beta'
    $channelFiles = $toPublish | ForEach-Object { Join-Path $signedDir $_ }
    Assert-ReleaseAssets $remote $channelFiles
    gh release edit beta --repo $repo --notes $body --draft=false
} catch {
    if ($previousDir) {
        Write-Warning 'Channel update failed. Restoring the previous manifests and signatures.'
        foreach ($name in $presentChannelAssets) {
            gh release upload beta (Join-Path $previousDir $name) --repo $repo --clobber
        }
    }
    throw
}
