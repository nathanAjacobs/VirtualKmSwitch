<#
    Renders logo.svg into the files that ship: the controller's icon (which is also the
    executable's, the tray icon's and the installer's) and the bundle's 64 px logo.

    Each size is drawn from the SVG at that size rather than scaled down from a large bitmap, so
    the small frames the tray and taskbar use stay sharp. 20 and 40 px are included for the tray at
    125% and the taskbar at 125-150% scaling, which otherwise get a blurry resample.

    Needs ImageMagick 7 with librsvg (the standard Windows build has it). Run from anywhere:

        powershell -ExecutionPolicy Bypass -File assets\render-icons.ps1
#>

$ErrorActionPreference = 'Stop'

$root = Split-Path -Parent $PSScriptRoot
$svg = Join-Path $PSScriptRoot 'logo.svg'
$ico = Join-Path $root 'src\csharp\VirtualKmSwitch.Gui\Assets\VirtualKmSwitch.ico'
$logo = Join-Path $root 'installer\bundle\logo.png'

$sizes = 16, 20, 24, 32, 40, 48, 64, 128, 256

$work = Join-Path ([IO.Path]::GetTempPath()) "vkms-icons-$PID"
New-Item -ItemType Directory -Force $work | Out-Null

try {
    $frames = foreach ($size in $sizes) {
        $png = Join-Path $work "$size.png"

        # The smallest sizes have their own drawing (logo-16.svg, logo-20.svg), redrawn on that
        # pixel grid: scaled down, the large one's strokes fall between pixels and blur.
        $source = Join-Path $PSScriptRoot "logo-$size.svg"
        if (Test-Path $source) {
            $density = 96
        }
        else {
            # logo.svg is 256 px, and librsvg takes 96 dpi as 1:1; this density draws it at $size px.
            $source = $svg
            $density = 96 * $size / 256
        }

        & magick -background none -density $density "RSVG:$source" -resize "${size}x${size}!" "PNG32:$png"
        if ($LASTEXITCODE -ne 0) { throw "magick failed rendering $size px" }
        $png
    }

    # Frames under 256 px are stored as bitmaps, which every icon API reads; 256 px as PNG.
    & magick @frames -strip -define png:compression-level=9 $ico
    if ($LASTEXITCODE -ne 0) { throw 'magick failed writing the icon' }

    Copy-Item (Join-Path $work '64.png') $logo -Force
}
finally {
    Remove-Item -Recurse -Force $work
}

Write-Host "Wrote $ico"
Write-Host "Wrote $logo"
