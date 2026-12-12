# Build crossfade-vsthost.exe, the VST3 plugin host.
#
#   .\vsthost\build.ps1                     # Release, x64
#   .\vsthost\build.ps1 -Configuration Debug
#
# Needs git and Visual Studio 2022 (or Build Tools) with the C++ workload.
# The first run fetches the parts of the VST3 SDK the host builds against
# (MIT licensed) into vsthost\vst3sdk\, pinned to the release below; keep
# it in step with fetch-sdk.sh. The host lands in
# vsthost\build\x64\<Configuration>\crossfade-vsthost.exe.
#
# x64 only: the host loads x64 plugins, which is what plugin vendors ship.
param(
    [ValidateSet('Release', 'Debug')] [string] $Configuration = 'Release'
)
$ErrorActionPreference = 'Stop'

$tag = 'v3.8.1_build_84'
$pins = [ordered]@{
    'pluginterfaces' = '4f547e8e102b47de4a8b8aaf343c73b700786372'
    'public.sdk'     = '586dc5e6c8012c3e4b01c79389375cbe96bdb1da'
}
$sdk = Join-Path $PSScriptRoot 'vst3sdk'
foreach ($name in $pins.Keys) {
    $dir = Join-Path $sdk $name
    if (-not (Test-Path (Join-Path $dir '.git'))) {
        $repo = 'https://github.com/steinbergmedia/vst3_' + $name.Replace('.', '_') + '.git'
        git -c advice.detachedHead=false clone --quiet --depth 1 --branch $tag $repo $dir
        if ($LASTEXITCODE -ne 0) { throw "could not fetch $repo" }
    }
    $actual = (git -C $dir rev-parse HEAD).Trim()
    if ($actual -ne $pins[$name]) { throw "$name`: expected $($pins[$name]), got $actual" }
}

$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
$msbuild = & $vswhere -latest -products * -requires Microsoft.Component.MSBuild `
    -find 'MSBuild\**\Bin\MSBuild.exe' | Select-Object -First 1
if (-not $msbuild) { throw 'MSBuild not found; install Visual Studio 2022 or its Build Tools.' }

& $msbuild (Join-Path $PSScriptRoot 'vsthost.vcxproj') /nologo /v:minimal `
    "/p:Configuration=$Configuration" '/p:Platform=x64'
if ($LASTEXITCODE -ne 0) { throw 'vsthost.vcxproj failed to build' }
Write-Host "VST host: $(Join-Path $PSScriptRoot "build\x64\$Configuration\crossfade-vsthost.exe")"
