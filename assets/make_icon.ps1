# Generates assets\rustmon.ico (16..256 px, PNG frames) with System.Drawing.
# Run:  powershell -NoProfile -File assets\make_icon.ps1
Add-Type -AssemblyName System.Drawing
$ErrorActionPreference = 'Stop'
$dir = Split-Path -Parent $MyInvocation.MyCommand.Path
$sizes = 16, 20, 24, 32, 40, 48, 64, 128, 256

function New-RoundRect([float]$x, [float]$y, [float]$w, [float]$h, [float]$r) {
    $p = New-Object System.Drawing.Drawing2D.GraphicsPath
    $d = 2 * $r
    $p.AddArc($x, $y, $d, $d, 180, 90)
    $p.AddArc($x + $w - $d, $y, $d, $d, 270, 90)
    $p.AddArc($x + $w - $d, $y + $h - $d, $d, $d, 0, 90)
    $p.AddArc($x, $y + $h - $d, $d, $d, 90, 90)
    $p.CloseFigure()
    $p
}

function Draw-Icon([int]$n) {
    $bmp = New-Object System.Drawing.Bitmap $n, $n, ([System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = 'AntiAlias'
    $g.PixelOffsetMode = 'HighQuality'
    $g.Clear([System.Drawing.Color]::Transparent)
    $s = $n / 256.0
    $small = $n -le 24

    # Panel: dark rounded square with a subtle vertical gradient and a rim
    $m = [Math]::Max(0.5, 8 * $s)
    $panel = New-RoundRect $m $m ($n - 2 * $m) ($n - 2 * $m) ([Math]::Max(2, 44 * $s))
    $bg = New-Object System.Drawing.Drawing2D.LinearGradientBrush (New-Object System.Drawing.PointF 0, 0), (New-Object System.Drawing.PointF 0, $n), ([System.Drawing.Color]::FromArgb(255, 38, 44, 54)), ([System.Drawing.Color]::FromArgb(255, 10, 12, 16))
    $g.FillPath($bg, $panel)
    $rim = New-Object System.Drawing.Pen ([System.Drawing.Color]::FromArgb(255, 70, 78, 90)), ([Math]::Max(1, 5 * $s))
    $g.DrawPath($rim, $panel)

    # Chart area
    $L = 30 * $s; $R = $n - 40 * $s; $T = 64 * $s; $B = $n - 40 * $s
    $g.SetClip($panel)

    if (-not $small) {
        $grid = New-Object System.Drawing.Pen ([System.Drawing.Color]::FromArgb(70, 120, 140, 160)), ([Math]::Max(1, 3 * $s))
        foreach ($q in 1..3) { $yy = $T + ($B - $T) * $q / 4; $g.DrawLine($grid, $L, $yy, $R, $yy) }
    }

    # CPU-style load trace (fractions of chart height, left -> right)
    $vals = if ($small) { 0.15, 0.35, 0.25, 0.85, 0.45, 0.6, 0.95 } else { 0.12, 0.28, 0.2, 0.42, 0.3, 0.88, 0.5, 0.62, 0.4, 0.78, 0.9 }
    $pts = New-Object 'System.Collections.Generic.List[System.Drawing.PointF]'
    for ($i = 0; $i -lt $vals.Count; $i++) {
        $x = $L + ($R - $L) * $i / ($vals.Count - 1)
        $y = $B - ($B - $T) * $vals[$i]
        $pts.Add((New-Object System.Drawing.PointF $x, $y))
    }

    # Filled area under the trace
    $area = New-Object System.Drawing.Drawing2D.GraphicsPath
    $area.AddLine($L, $B, $pts[0].X, $pts[0].Y)
    $area.AddLines($pts.ToArray())
    $area.AddLine($pts[$pts.Count - 1].X, $pts[$pts.Count - 1].Y, $R, $B)
    $area.CloseFigure()
    $fill = New-Object System.Drawing.Drawing2D.LinearGradientBrush (New-Object System.Drawing.PointF 0, $T), (New-Object System.Drawing.PointF 0, $B), ([System.Drawing.Color]::FromArgb(200, 60, 200, 110)), ([System.Drawing.Color]::FromArgb(40, 30, 110, 60))
    $g.FillPath($fill, $area)

    # Glow + bright line
    $lw = [Math]::Max(1.6, 10 * $s)
    if (-not $small) {
        $glow = New-Object System.Drawing.Pen ([System.Drawing.Color]::FromArgb(55, 110, 255, 160)), ($lw * 2.2)
        $glow.LineJoin = 'Round'; $glow.StartCap = 'Round'; $glow.EndCap = 'Round'
        $g.DrawLines($glow, $pts.ToArray())
    }
    $line = New-Object System.Drawing.Pen ([System.Drawing.Color]::FromArgb(255, 120, 255, 160)), $lw
    $line.LineJoin = 'Round'; $line.StartCap = 'Round'; $line.EndCap = 'Round'
    $g.DrawLines($line, $pts.ToArray())

    # Hot dot on the newest sample
    $last = $pts[$pts.Count - 1]
    $dr = [Math]::Max(1.5, 15 * $s)
    $dot = New-Object System.Drawing.SolidBrush ([System.Drawing.Color]::FromArgb(255, 255, 150, 70))
    $g.FillEllipse($dot, $last.X - $dr, $last.Y - $dr, 2 * $dr, 2 * $dr)

    # Orange "network" baseline strip along the bottom (larger sizes only)
    if ($n -ge 32) {
        $sb = New-Object System.Drawing.SolidBrush ([System.Drawing.Color]::FromArgb(255, 255, 150, 70))
        $bw = ($R - $L) / 9
        $hs = 0.4, 0.7, 0.5, 1.0, 0.6, 0.85, 0.45
        for ($i = 0; $i -lt $hs.Count; $i++) {
            $h = 14 * $s * $hs[$i] + [Math]::Max(1, 3 * $s)
            $x = $L + $i * ($R - $L) / $hs.Count
            $g.FillRectangle($sb, $x, $n - 22 * $s - $h, [Math]::Max(1, $bw * 0.8), $h)
        }
    }
    $g.Dispose()
    $bmp
}

$frames = @()
# Classic 32-bpp DIB frame: BITMAPINFOHEADER (height doubled), bottom-up BGRA rows, empty AND mask.
function Get-DibBytes([System.Drawing.Bitmap]$b) {
    $n = $b.Width
    $ms = New-Object System.IO.MemoryStream
    $bw = New-Object System.IO.BinaryWriter $ms
    $bw.Write([UInt32]40); $bw.Write([Int32]$n); $bw.Write([Int32]($n * 2))
    $bw.Write([UInt16]1); $bw.Write([UInt16]32); $bw.Write([UInt32]0)
    $maskStride = [int]([Math]::Ceiling($n / 32.0) * 4)
    $bw.Write([UInt32]($n * $n * 4 + $maskStride * $n))
    $bw.Write([Int32]0); $bw.Write([Int32]0); $bw.Write([UInt32]0); $bw.Write([UInt32]0)
    $rect = New-Object System.Drawing.Rectangle 0, 0, $n, $n
    $bd = $b.LockBits($rect, 'ReadOnly', [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $px = New-Object byte[] ($bd.Stride * $n)
    [System.Runtime.InteropServices.Marshal]::Copy($bd.Scan0, $px, 0, $px.Length)
    $b.UnlockBits($bd)
    for ($y = $n - 1; $y -ge 0; $y--) { $bw.Write($px, $y * $bd.Stride, $n * 4) }
    $bw.Write((New-Object byte[] ($maskStride * $n)))
    $bw.Flush()
    $ms.ToArray()
}

foreach ($n in $sizes) {
    $b = Draw-Icon $n
    if ($n -ge 256) {
        $ms = New-Object System.IO.MemoryStream
        $b.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
        $b.Save((Join-Path $dir 'rustmon_256.png'), [System.Drawing.Imaging.ImageFormat]::Png)
        $frames += , @($n, $ms.ToArray())
    } else {
        $frames += , @($n, (Get-DibBytes $b))
    }
    $b.Dispose()
}

# ICO container: header, directory entries, then image blobs (DIB, PNG for 256)
$out = New-Object System.IO.MemoryStream
$w = New-Object System.IO.BinaryWriter $out
$w.Write([UInt16]0); $w.Write([UInt16]1); $w.Write([UInt16]$frames.Count)
$offset = 6 + 16 * $frames.Count
foreach ($f in $frames) {
    $n = $f[0]; $data = $f[1]
    $dim = if ($n -ge 256) { 0 } else { $n }
    $w.Write([byte]$dim); $w.Write([byte]$dim); $w.Write([byte]0); $w.Write([byte]0)
    $w.Write([UInt16]1); $w.Write([UInt16]32)
    $w.Write([UInt32]$data.Length); $w.Write([UInt32]$offset)
    $offset += $data.Length
}
foreach ($f in $frames) { $w.Write([byte[]]$f[1]) }
$w.Flush()
[System.IO.File]::WriteAllBytes((Join-Path $dir 'rustmon.ico'), $out.ToArray())
"wrote $(Join-Path $dir 'rustmon.ico') ($($out.Length) bytes)"
