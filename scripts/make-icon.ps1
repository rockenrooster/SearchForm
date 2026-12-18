<#
.SYNOPSIS
    Draws SearchForm's app icon (assets\SearchForm.ico, 16-256 px) and a preview sheet.

.DESCRIPTION
    A rounded square with a teal-to-blue gradient and a soft top sheen, and a white magnifying glass whose lens
    holds three result lines from 32 px up. Every shape is drawn here (no font glyphs). Each size is drawn at 4x
    and scaled down; the small sizes (16-24 px) use heavier strokes so they stay readable. The .ico holds PNG
    images (Windows Vista and later read them at every size). SwitchForm's make-icon.ps1, redrawn.

.PARAMETER Preview
    Also write assets\icon-preview.png: every size at 1x, and the large ones on dark and light backgrounds.
#>
param([switch]$Preview)

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$assets = Join-Path $PSScriptRoot '..\assets'
New-Item -ItemType Directory -Force $assets | Out-Null

$top = [System.Drawing.Color]::FromArgb(255, 0x14, 0xB8, 0xA6)     # teal
$bottom = [System.Drawing.Color]::FromArgb(255, 0x25, 0x63, 0xEB)  # blue

function New-RoundRect([single]$x, [single]$y, [single]$w, [single]$h, [single]$r) {
    $p = [System.Drawing.Drawing2D.GraphicsPath]::new()
    $d = 2 * $r
    $p.AddArc($x, $y, $d, $d, 180, 90)
    $p.AddArc($x + $w - $d, $y, $d, $d, 270, 90)
    $p.AddArc($x + $w - $d, $y + $h - $d, $d, $d, 0, 90)
    $p.AddArc($x, $y + $h - $d, $d, $d, 90, 90)
    $p.CloseFigure()
    $p
}

# A magnifying glass in a `size` box centred on (cx, cy): a ring for the lens and a round-capped handle to the
# lower right. With `lines`, three short result lines inside the lens. `weight` scales the strokes.
function Draw-Magnifier($g, [System.Drawing.Color]$color, [single]$cx, [single]$cy, [single]$size, [single]$weight, [bool]$lines) {
    $r = $size * 0.30                       # the lens's radius
    $lx = $cx - $size * 0.10; $ly = $cy - $size * 0.10
    $ring = [System.Drawing.Pen]::new($color, $size * 0.085 * $weight)
    $g.DrawEllipse($ring, $lx - $r, $ly - $r, 2 * $r, 2 * $r)
    $handle = [System.Drawing.Pen]::new($color, $size * 0.13 * $weight)
    $handle.StartCap = 'Round'; $handle.EndCap = 'Round'
    $a = [math]::Sqrt(0.5)
    $g.DrawLine($handle, $lx + $r * $a * 1.08, $ly + $r * $a * 1.08, $cx + $size * 0.36, $cy + $size * 0.36)
    if ($lines) {
        $pen = [System.Drawing.Pen]::new($color, $size * 0.045)
        $pen.StartCap = 'Round'; $pen.EndCap = 'Round'
        foreach ($i in -1, 0, 1) {
            $y = $ly + $i * $r * 0.36
            $half = $r * (0.52 - 0.10 * [math]::Abs($i))
            $g.DrawLine($pen, $lx - $half, $y, $lx + $half * (0.6 + 0.4 * ($i -ne 0)), $y)
        }
        $pen.Dispose()
    }
    $ring.Dispose(); $handle.Dispose()
}

function New-Icon([int]$size) {
    $k = 4
    $S = [single]($size * $k)
    $big = [System.Drawing.Bitmap]::new([int]$S, [int]$S, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($big)
    $g.SmoothingMode = 'AntiAlias'
    $g.PixelOffsetMode = 'HighQuality'
    $g.Clear([System.Drawing.Color]::Transparent)

    $small = $size -le 24
    $inset = if ($small) { $S * 0.02 } else { $S * 0.055 }
    $w = $S - 2 * $inset
    $card = New-RoundRect $inset $inset $w $w ($w * 0.24)

    # Soft shadow under the card (large sizes only).
    if (-not $small) {
        for ($i = 4; $i -ge 1; $i--) {
            $sh = New-RoundRect $inset ($inset + $S * 0.012 * $i) $w $w ($w * 0.24)
            $b = [System.Drawing.SolidBrush]::new([System.Drawing.Color]::FromArgb(14, 20, 10, 60))
            $g.FillPath($b, $sh)
        }
    }

    $rect = [System.Drawing.RectangleF]::new($inset, $inset, $w, $w)
    $grad = [System.Drawing.Drawing2D.LinearGradientBrush]::new($rect, $top, $bottom, [single]55)
    $g.FillPath($grad, $card)

    # Sheen: a white wash over the top half, fading out.
    $g.SetClip($card)
    $sheenRect = [System.Drawing.RectangleF]::new($inset, $inset, $w, $w * 0.55)
    $sheen = [System.Drawing.Drawing2D.LinearGradientBrush]::new($sheenRect,
        [System.Drawing.Color]::FromArgb(56, 255, 255, 255), [System.Drawing.Color]::FromArgb(0, 255, 255, 255), [single]90)
    $g.FillRectangle($sheen, $sheenRect)
    $g.ResetClip()
    # Hairline edge.
    $edge = [System.Drawing.Pen]::new([System.Drawing.Color]::FromArgb(70, 255, 255, 255), [single]($S * 0.012))
    $g.DrawPath($edge, $card)

    $shade = [System.Drawing.Color]::FromArgb(60, 10, 30, 80)
    if ($small) {
        Draw-Magnifier $g ([System.Drawing.Color]::White) ($S / 2) ($S / 2) ($w * 0.95) 1.35 $false
    } else {
        Draw-Magnifier $g $shade ($S / 2) ($S / 2 + $S * 0.015) ($w * 0.86) 1.0 $true
        Draw-Magnifier $g ([System.Drawing.Color]::White) ($S / 2) ($S / 2) ($w * 0.86) 1.0 $true
    }
    $g.Dispose()

    $out = [System.Drawing.Bitmap]::new($size, $size, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g2 = [System.Drawing.Graphics]::FromImage($out)
    $g2.InterpolationMode = 'HighQualityBicubic'
    $g2.PixelOffsetMode = 'HighQuality'
    $g2.CompositingQuality = 'HighQuality'
    $g2.DrawImage($big, 0, 0, $size, $size)
    $g2.Dispose(); $big.Dispose()
    $out
}

$sizes = 16, 20, 24, 32, 40, 48, 64, 96, 128, 256
$images = @{}
foreach ($s in $sizes) { $images[$s] = New-Icon $s }

# The .ico: a directory of PNG images.
$pngs = foreach ($s in $sizes) {
    $ms = [System.IO.MemoryStream]::new()
    $images[$s].Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
    , $ms.ToArray()
}
$ico = [System.IO.MemoryStream]::new()
$bw = [System.IO.BinaryWriter]::new($ico)
$bw.Write([uint16]0); $bw.Write([uint16]1); $bw.Write([uint16]$sizes.Count)
$offset = 6 + 16 * $sizes.Count
for ($i = 0; $i -lt $sizes.Count; $i++) {
    $s = $sizes[$i]
    $bw.Write([byte]($s % 256)); $bw.Write([byte]($s % 256)); $bw.Write([byte]0); $bw.Write([byte]0)
    $bw.Write([uint16]1); $bw.Write([uint16]32)
    $bw.Write([uint32]$pngs[$i].Length); $bw.Write([uint32]$offset)
    $offset += $pngs[$i].Length
}
foreach ($p in $pngs) { $bw.Write($p) }
$bw.Flush()
[System.IO.File]::WriteAllBytes((Join-Path $assets 'SearchForm.ico'), $ico.ToArray())
Write-Host "wrote assets\SearchForm.ico ($($sizes -join ', ') px)"

if ($Preview) {
    $W = 900; $H = 420
    $sheet = [System.Drawing.Bitmap]::new($W, $H)
    $g = [System.Drawing.Graphics]::FromImage($sheet)
    $g.Clear([System.Drawing.Color]::FromArgb(255, 32, 32, 32))
    $g.FillRectangle([System.Drawing.SolidBrush]::new([System.Drawing.Color]::FromArgb(255, 243, 243, 243)), 0, 210, $W, 210)
    foreach ($band in 0, 1) {
        $x = 16
        foreach ($s in $sizes) {
            if ($s -gt 128) { continue }
            $g.DrawImage($images[$s], $x, 16 + 210 * $band + (128 - $s) / 2, $s, $s)
            $x += $s + 16
        }
        $g.DrawImage($images[256], $W - 16 - 178, 16 + 210 * $band, 178, 178)
    }
    $g.Dispose()
    $sheet.Save((Join-Path $assets 'icon-preview.png'), [System.Drawing.Imaging.ImageFormat]::Png)
    Write-Host 'wrote assets\icon-preview.png'
}
