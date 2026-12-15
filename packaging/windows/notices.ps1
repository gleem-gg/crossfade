# Puts the licenses of everything the installer contains into the staged app:
#
#   THIRD-PARTY-NOTICES.txt  what is included, where its source is, and the
#                            licenses of the Rust crates
#   licenses\<library>\      the licenses of the libraries in bin\
#
# Fails when bin\ has a DLL this script does not know, so that none is
# shipped without its license.
param(
    [Parameter(Mandatory)] [string] $Stage,
    [Parameter(Mandatory)] [string] $GtkRoot,
    # The app, as people know it, and the crate that is it.
    [Parameter(Mandatory)] [string] $App,
    [Parameter(Mandatory)] [string] $Package,
    # More paragraphs, one per string.
    [string[]] $Extra = @()
)
$ErrorActionPreference = 'Stop'

# DLL names, the library (its folder in the GTK bundle's share\doc, or a file
# in licenses\ where the bundle has none), license, source.
$libraries = @(
    @('^gtk-4-', 'gtk4', 'LGPL-2.1-or-later', 'https://gitlab.gnome.org/GNOME/gtk'),
    @('^adwaita-1-', 'libadwaita', 'LGPL-2.1-or-later', 'https://gitlab.gnome.org/GNOME/libadwaita'),
    @('^(glib|gio|gobject|gmodule|gthread)-2\.0-', 'glib', 'LGPL-2.1-or-later', 'https://gitlab.gnome.org/GNOME/glib'),
    @('^gdk_pixbuf-', 'gdk-pixbuf', 'LGPL-2.1-or-later', 'https://gitlab.gnome.org/GNOME/gdk-pixbuf'),
    @('^rsvg-2-', 'librsvg', 'LGPL-2.1-or-later', 'https://gitlab.gnome.org/GNOME/librsvg'),
    @('^pango', 'pango', 'LGPL-2.1-or-later', 'https://gitlab.gnome.org/GNOME/pango'),
    @('^cairo', 'cairo', 'LGPL-2.1-only OR MPL-1.1', 'https://gitlab.freedesktop.org/cairo/cairo'),
    @('^fribidi-', 'fribidi', 'LGPL-2.1-or-later', 'https://github.com/fribidi/fribidi'),
    @('^intl', 'gettext', 'LGPL-2.1-or-later (libintl)', 'https://www.gnu.org/software/gettext/'),
    @('^iconv', 'win-iconv', 'public domain', 'https://github.com/win-iconv/win-iconv'),
    @('^epoxy-', 'libepoxy', 'MIT', 'https://github.com/anholt/libepoxy'),
    @('^ffi-', 'libffi', 'MIT', 'https://github.com/libffi/libffi'),
    @('^fontconfig-', 'fontconfig', 'HPND-sell-variant and others', 'https://gitlab.freedesktop.org/fontconfig/fontconfig'),
    @('^freetype-', 'freetype', 'FTL', 'https://gitlab.freedesktop.org/freetype/freetype'),
    @('^graphene-', 'graphene', 'MIT', 'https://github.com/ebassi/graphene'),
    @('^harfbuzz', 'harfbuzz', 'MIT-Modern-Variant', 'https://github.com/harfbuzz/harfbuzz'),
    @('^(jpeg|turbojpeg)', 'libjpeg-turbo', 'IJG AND BSD-3-Clause', 'https://github.com/libjpeg-turbo/libjpeg-turbo'),
    @('^libexpat', 'expat', 'MIT', 'https://github.com/libexpat/libexpat'),
    @('^libpng', 'libpng', 'libpng-2.0', 'http://www.libpng.org/pub/png/libpng.html'),
    @('^pcre2-', 'pcre2', 'BSD-3-Clause', 'https://github.com/PCRE2Project/pcre2'),
    @('^pixman-', 'pixman', 'MIT', 'https://gitlab.freedesktop.org/pixman/pixman'),
    @('^tiff', 'tiff', 'libtiff', 'https://gitlab.com/libtiff/libtiff'),
    @('^xml2-', 'libxml2', 'MIT', 'https://gitlab.gnome.org/GNOME/libxml2'),
    @('^zlib', 'zlib', 'Zlib', 'https://github.com/madler/zlib')
)
# Microsoft's C++ runtime may be shipped with apps as it is.
$microsoft = '^(concrt|msvcp|vccorlib|vcruntime)140'

$used = [ordered]@{}
foreach ($dll in Get-ChildItem (Join-Path $Stage 'bin') -Filter *.dll | Sort-Object Name) {
    if ($dll.Name -match $microsoft) { continue }
    $library = $libraries | Where-Object { $dll.Name -match $_[0] } | Select-Object -First 1
    if (-not $library) { throw "no license known for $($dll.Name): add it to notices.ps1" }
    if (-not $used.Contains($library[1])) { $used[$library[1]] = @{ Library = $library; Files = @() } }
    $used[$library[1]].Files += $dll.Name
}
# The icon theme in share\icons.
$used['adwaita-icon-theme'] = @{
    Library = @('', 'adwaita-icon-theme', 'LGPL-3.0-only OR CC-BY-SA-3.0', 'https://gitlab.gnome.org/GNOME/adwaita-icon-theme')
    Files = @('share\icons\Adwaita')
}

$licenses = New-Item -ItemType Directory -Force (Join-Path $Stage 'licenses')
foreach ($name in $used.Keys) {
    $dest = New-Item -ItemType Directory -Force (Join-Path $licenses $name)
    $doc = Join-Path $GtkRoot "share\doc\$name"
    $ours = Join-Path $PSScriptRoot "licenses\$name.txt"
    if (Test-Path $ours) {
        Copy-Item $ours (Join-Path $dest 'LICENSE.txt')
    } elseif ($name -eq 'glib') {
        Copy-Item (Join-Path $doc '*.txt') $dest
    } elseif ($name -eq 'tiff') {
        Copy-Item (Join-Path $doc 'manual\html\_sources\project\license.rst.txt') (Join-Path $dest 'LICENSE.txt')
    } else {
        Get-ChildItem $doc -File | Where-Object Name -match '^(COPYING|LICEN[SC]E|README\.ijg)' | Copy-Item -Destination $dest
    }
    if (-not (Get-ChildItem $dest)) { throw "the GTK bundle has no license for $name" }
}

# ---- Rust crates ---------------------------------------------------------------
# Everything that is compiled in: no build scripts' or tests' crates.
$json = cargo metadata --format-version 1 --locked --filter-platform x86_64-pc-windows-msvc
if ($LASTEXITCODE -ne 0) { throw 'cargo metadata failed' }
$metadata = ($json -join "`n") | ConvertFrom-Json
$packages = @{}; foreach ($p in $metadata.packages) { $packages[$p.id] = $p }
$nodes = @{}; foreach ($n in $metadata.resolve.nodes) { $nodes[$n.id] = $n }
$queue = New-Object System.Collections.Queue
$seen = @{}
$metadata.packages | Where-Object { $_.name -eq $Package -and -not $_.source } | ForEach-Object { $queue.Enqueue($_.id) }
if ($queue.Count -ne 1) { throw "no crate $Package in this workspace" }
while ($queue.Count) {
    $id = $queue.Dequeue()
    if ($seen.ContainsKey($id)) { continue }
    $seen[$id] = $true
    foreach ($dep in $nodes[$id].deps) {
        # kind is null for a normal dependency.
        if ($dep.dep_kinds | Where-Object { -not $_.kind }) { $queue.Enqueue($dep.pkg) }
    }
}
$crates = $seen.Keys | ForEach-Object { $packages[$_] } | Where-Object source | Sort-Object name, version

# The same text once, with everything it is the license of.
$texts = [ordered]@{}
$without = @()
foreach ($crate in $crates) {
    $files = @(Get-ChildItem (Split-Path $crate.manifest_path) -File |
            Where-Object Name -match '^(LICEN[SC]E|COPYING|COPYRIGHT|NOTICE|UNLICENSE)')
    # Of "MIT OR something", we take MIT.
    $mit = @($files | Where-Object Name -match 'MIT')
    if ($crate.license -match '\bMIT\b' -and $crate.license -match ' OR |/' -and $crate.license -notmatch ' AND ' -and $mit) {
        $files = $mit + @($files | Where-Object Name -match '^(NOTICE|COPYRIGHT)')
    }
    if (-not $files) { $without += $crate }
    foreach ($file in $files) {
        $text = (Get-Content -Raw -Encoding utf8 $file.FullName).Trim() -replace "`r`n", "`n"
        $key = $text -replace '\s+', ' '
        if (-not $texts.Contains($key)) { $texts[$key] = @{ Text = $text; Crates = @() } }
        $texts[$key].Crates += "$($crate.name) $($crate.version)"
    }
}

# ---- The file --------------------------------------------------------------------
$rule = '-' * 78
$out = New-Object System.Collections.Generic.List[string]
$out.Add("$App includes the following software of others. Thank you!")
$out.Add('')
$out.Add('LIBRARIES')
$out.Add('')
$out.Add('Files in bin\, unchanged, each under its own license (see licenses\). They are')
$out.Add('separate DLLs, so you can replace them with your own builds. They come from')
$out.Add('gvsbuild (https://github.com/wingtk/gvsbuild), which has the exact versions,')
$out.Add('source downloads and patches of all of them.')
foreach ($name in $used.Keys) {
    $entry = $used[$name]
    $out.Add('')
    $out.Add("$name ($($entry.Library[2]))")
    $out.Add("  $($entry.Files -join ', ')")
    $out.Add("  $($entry.Library[3])")
}
foreach ($paragraph in $Extra) { $out.Add(''); $out.Add($paragraph) }
$out.Add('')
$out.Add('RUST CRATES')
$out.Add('')
$out.Add('Compiled into the program. Their source: https://crates.io/crates/<name>')
$out.Add('')
foreach ($crate in $crates) { $out.Add("$($crate.name) $($crate.version) ($($crate.license))") }
if ($without) {
    $out.Add('')
    $out.Add('Published without a license file; by:')
    foreach ($crate in $without) { $out.Add("$($crate.name) $($crate.version) ($($crate.license)): $($crate.authors -join ', ') $($crate.repository)".TrimEnd()) }
}
foreach ($entry in $texts.Values) {
    $out.Add('')
    $out.Add($rule)
    $out.Add($entry.Crates -join ', ')
    $out.Add($rule)
    $out.Add('')
    $out.Add($entry.Text)
}
$file = Join-Path $Stage 'THIRD-PARTY-NOTICES.txt'
[IO.File]::WriteAllText($file, (($out -join "`n") -replace "`n", "`r`n") + "`r`n", (New-Object Text.UTF8Encoding $true))
Write-Host "Notices: $($used.Count) libraries, $(@($crates).Count) crates ($(@($without).Count) without a license file)"
