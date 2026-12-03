# Draws the Tailpipe icon: a blue (#2563EB) rounded tile with a white pipe elbow.
# Writes assets\tailpipe.ico (16/32/48/256, PNG-compressed entries) and assets\tailpipe-256.png.
# Run once from anywhere:  powershell -ExecutionPolicy Bypass -File tools\make_icon.ps1
# Windows PowerShell 5.1 or later (System.Drawing).

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing

$assets = Join-Path (Split-Path $PSScriptRoot -Parent) 'assets'
New-Item -ItemType Directory -Force $assets | Out-Null

function New-RoundedRect([single]$x, [single]$y, [single]$w, [single]$h, [single]$r) {
    $p = New-Object System.Drawing.Drawing2D.GraphicsPath
    $d = 2 * $r
    $p.AddArc($x, $y, $d, $d, 180, 90)
    $p.AddArc($x + $w - $d, $y, $d, $d, 270, 90)
    $p.AddArc($x + $w - $d, $y + $h - $d, $d, $d, 0, 90)
    $p.AddArc($x, $y + $h - $d, $d, $d, 90, 90)
    $p.CloseFigure()
    return $p
}

# One square image of $n pixels. All geometry is in units of the side, so every size is drawn
# fresh instead of being scaled down from 256.
function New-IconBitmap([int]$n) {
    $bmp = New-Object System.Drawing.Bitmap($n, $n, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
    $g.Clear([System.Drawing.Color]::Transparent)

    $u = [single]$n
    $inset = [Math]::Max(0.5, $u * 0.02)
    $tile = New-RoundedRect $inset $inset ($u - 2 * $inset) ($u - 2 * $inset) ($u * 0.22)
    $blue = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(255, 0x25, 0x63, 0xEB))
    $g.FillPath($blue, $tile)

    $white = [System.Drawing.Color]::White
    $pen = New-Object System.Drawing.Pen($white, ($u * 0.15))
    $pen.StartCap = [System.Drawing.Drawing2D.LineCap]::Flat
    $pen.EndCap = [System.Drawing.Drawing2D.LineCap]::Flat
    $pen.LineJoin = [System.Drawing.Drawing2D.LineJoin]::Round

    # The pipe: in from the left, a rounded 90-degree bend, out at the bottom.
    $r = $u * 0.16
    $x0 = $u * 0.275; $y0 = $u * 0.335
    $x1 = $u * 0.665; $y1 = $u * 0.725
    $pipe = New-Object System.Drawing.Drawing2D.GraphicsPath
    $pipe.AddLine($x0, $y0, ($x1 - $r), $y0)
    $pipe.AddArc(($x1 - 2 * $r), $y0, (2 * $r), (2 * $r), 270, 90)
    $pipe.AddLine($x1, ($y0 + $r), $x1, $y1)
    $g.DrawPath($pen, $pipe)

    # Flanges at both ends.
    $brush = New-Object System.Drawing.SolidBrush($white)
    $fw = $u * 0.075; $fl = $u * 0.27; $fr = [Math]::Max(0.5, $u * 0.02)
    $g.FillPath($brush, (New-RoundedRect ($x0 - $fw) ($y0 - $fl / 2) $fw $fl $fr))
    $g.FillPath($brush, (New-RoundedRect ($x1 - $fl / 2) $y1 $fl $fw $fr))

    $g.Dispose()
    return $bmp
}

function Get-PngBytes($bmp) {
    $ms = New-Object System.IO.MemoryStream
    $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
    return , $ms.ToArray()
}

# A classic icon image: BITMAPINFOHEADER (height doubled for the mask), bottom-up BGRA rows,
# then an all-zero AND mask (the alpha channel does the masking).
function Get-DibBytes($bmp) {
    $n = $bmp.Width
    $rect = New-Object System.Drawing.Rectangle(0, 0, $n, $n)
    $data = $bmp.LockBits($rect, [System.Drawing.Imaging.ImageLockMode]::ReadOnly, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $pixels = New-Object byte[] ($data.Stride * $n)
    [System.Runtime.InteropServices.Marshal]::Copy($data.Scan0, $pixels, 0, $pixels.Length)
    $bmp.UnlockBits($data)
    $maskRow = [int]([Math]::Ceiling($n / 32.0) * 4)
    $ms = New-Object System.IO.MemoryStream
    $w = New-Object System.IO.BinaryWriter($ms)
    $w.Write([UInt32]40); $w.Write([Int32]$n); $w.Write([Int32]($n * 2))
    $w.Write([UInt16]1); $w.Write([UInt16]32); $w.Write([UInt32]0)
    $w.Write([UInt32]($n * $n * 4 + $maskRow * $n)); $w.Write([Int32]0); $w.Write([Int32]0)
    $w.Write([UInt32]0); $w.Write([UInt32]0)
    for ($y = $n - 1; $y -ge 0; $y--) { $w.Write($pixels, $y * $data.Stride, $n * 4) }
    $w.Write((New-Object byte[] ($maskRow * $n)))
    $w.Flush()
    return , $ms.ToArray()
}

# 16/32/48 as classic images (every reader takes them), 256 as PNG (the Vista+ convention).
$sizes = 16, 32, 48, 256
$images = @()
foreach ($s in $sizes) {
    $bmp = New-IconBitmap $s
    if ($s -eq 256) {
        $images += , (Get-PngBytes $bmp)
        $bmp.Save((Join-Path $assets 'tailpipe-256.png'), [System.Drawing.Imaging.ImageFormat]::Png)
    } else {
        $images += , (Get-DibBytes $bmp)
    }
    $bmp.Dispose()
}

# ICO: ICONDIR, one ICONDIRENTRY per image, then the image data.
$ms = New-Object System.IO.MemoryStream
$w = New-Object System.IO.BinaryWriter($ms)
$w.Write([UInt16]0); $w.Write([UInt16]1); $w.Write([UInt16]$sizes.Count)
$offset = 6 + 16 * $sizes.Count
for ($i = 0; $i -lt $sizes.Count; $i++) {
    $s = $sizes[$i]; $len = $images[$i].Length
    $dim = if ($s -ge 256) { 0 } else { $s }
    $w.Write([byte]$dim); $w.Write([byte]$dim); $w.Write([byte]0); $w.Write([byte]0)
    $w.Write([UInt16]1); $w.Write([UInt16]32); $w.Write([UInt32]$len); $w.Write([UInt32]$offset)
    $offset += $len
}
foreach ($img in $images) { $w.Write($img) }
$w.Flush()
[System.IO.File]::WriteAllBytes((Join-Path $assets 'tailpipe.ico'), $ms.ToArray())
Write-Output "wrote $assets\tailpipe.ico and tailpipe-256.png"
