$ErrorActionPreference = "Stop"
Add-Type -AssemblyName System.Drawing

$rootDir = Split-Path -Parent $PSScriptRoot
$assetsDir = Join-Path $rootDir "assets"
if (!(Test-Path $assetsDir)) {
    New-Item -ItemType Directory -Path $assetsDir | Out-Null
}

function New-RoundedRectPath([float]$x, [float]$y, [float]$w, [float]$h, [float]$r) {
    $path = New-Object System.Drawing.Drawing2D.GraphicsPath
    $d = $r * 2
    $path.AddArc($x, $y, $d, $d, 180, 90)
    $path.AddArc($x + $w - $d, $y, $d, $d, 270, 90)
    $path.AddArc($x + $w - $d, $y + $h - $d, $d, $d, 0, 90)
    $path.AddArc($x, $y + $h - $d, $d, $d, 90, 90)
    $path.CloseFigure()
    return $path
}

function Render-IconBitmap([int]$size) {
    $masterSize = 512
    $master = New-Object System.Drawing.Bitmap($masterSize, $masterSize, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($master)
    $g.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $g.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
    $g.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
    $g.Clear([System.Drawing.Color]::Transparent)

    # 외곽 둥근 사각형 (앱 Fluent 다크 UI와 어울리는 차콜 슬레이트 그라데이션 - ColorBlend로 래핑 심 제거)
    $boxX = 36.0; $boxY = 36.0; $boxW = 440.0; $boxH = 440.0; $boxR = 92.0
    $boxPath = New-RoundedRectPath $boxX $boxY $boxW $boxH $boxR
    $bgBrush = New-Object System.Drawing.Drawing2D.LinearGradientBrush(
        [System.Drawing.PointF]::new(36, 36),
        [System.Drawing.PointF]::new(476, 476),
        [System.Drawing.Color]::FromArgb(255, 78, 82, 92),
        [System.Drawing.Color]::FromArgb(255, 28, 30, 35)
    )
    $blend = New-Object System.Drawing.Drawing2D.ColorBlend(3)
    $blend.Colors = @(
        [System.Drawing.Color]::FromArgb(255, 82, 86, 96),
        [System.Drawing.Color]::FromArgb(255, 48, 50, 58),
        [System.Drawing.Color]::FromArgb(255, 28, 30, 35)
    )
    $blend.Positions = [float[]]@(0.0, 0.45, 1.0)
    $bgBrush.InterpolationColors = $blend
    $g.FillPath($bgBrush, $boxPath)

    # UI 보더(#71717A ~ #A1A1AA 계열) 외곽선
    $borderPen = New-Object System.Drawing.Pen([System.Drawing.Color]::FromArgb(220, 152, 158, 170), 12)
    $g.DrawPath($borderPen, $boxPath)

    # 내부 상단 은은한 림 하이라이트 (단색 펜으로 래핑 없음)
    $panelPath = New-RoundedRectPath 64.0 64.0 384.0 384.0 68.0
    $panelPen = New-Object System.Drawing.Pen([System.Drawing.Color]::FromArgb(45, 255, 255, 255), 4)
    $g.DrawPath($panelPen, $panelPath)

    # 중앙 매트 블랙 지퍼 트랙
    $trackW = 72.0
    $trackX = (512.0 - $trackW) / 2.0
    $trackPath = New-RoundedRectPath $trackX 58.0 $trackW 318.0 16.0
    $trackBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(255, 18, 19, 23))
    $g.FillPath($trackBrush, $trackPath)

    # UI FolderIcon 계열 웜 앰버/골드 지퍼 이빨 (#EAB308 / #FACC15)
    $toothBrushLeft = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(255, 234, 179, 8))
    $toothBrushRight = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(255, 250, 204, 21))
    $y = 76.0
    $step = 34.0
    for ($i = 0; $i -lt 8; $i++) {
        $ly = $y + $i * $step
        $lp = New-RoundedRectPath ($trackX + 8.0) $ly 27.0 14.0 5.0
        $g.FillPath($toothBrushLeft, $lp)
        $lp.Dispose()

        $ry = $ly + 16.0
        $rp = New-RoundedRectPath ($trackX + 37.0) $ry 27.0 14.0 5.0
        $g.FillPath($toothBrushRight, $rp)
        $rp.Dispose()
    }

    # 브러시드 실버 지퍼 슬라이더 몸체 (#F4F4F5 -> #CBD5E1)
    $sliderW = 108.0; $sliderH = 94.0
    $sliderX = (512.0 - $sliderW) / 2.0
    $sliderY = 308.0
    $sliderShadow = New-RoundedRectPath ($sliderX + 2.0) ($sliderY + 6.0) $sliderW $sliderH 22.0
    $shadowBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(110, 0, 0, 0))
    $g.FillPath($shadowBrush, $sliderShadow)

    $sliderPath = New-RoundedRectPath $sliderX $sliderY $sliderW $sliderH 22.0
    $sliderBrush = New-Object System.Drawing.Drawing2D.LinearGradientBrush(
        [System.Drawing.PointF]::new($sliderX, $sliderY),
        [System.Drawing.PointF]::new($sliderX, $sliderY + $sliderH),
        [System.Drawing.Color]::FromArgb(255, 248, 250, 252),
        [System.Drawing.Color]::FromArgb(255, 194, 200, 210)
    )
    $g.FillPath($sliderBrush, $sliderPath)
    $sliderPen = New-Object System.Drawing.Pen([System.Drawing.Color]::FromArgb(255, 39, 41, 48), 6)
    $g.DrawPath($sliderPen, $sliderPath)

    # 지퍼 손잡이 구멍 + 상단 링 바
    $holeW = 46.0; $holeH = 34.0
    $holeX = (512.0 - $holeW) / 2.0
    $holeY = $sliderY + 42.0
    $holePath = New-RoundedRectPath $holeX $holeY $holeW $holeH 12.0
    $holeBrush = New-Object System.Drawing.SolidBrush([System.Drawing.Color]::FromArgb(255, 34, 36, 42))
    $g.FillPath($holeBrush, $holePath)

    $pullBarPath = New-RoundedRectPath ((512.0 - 38.0) / 2.0) ($sliderY + 14.0) 38.0 16.0 6.0
    $g.FillPath($holeBrush, $pullBarPath)

    $pullBarPath.Dispose()
    $holeBrush.Dispose()
    $holePath.Dispose()
    $sliderPen.Dispose()
    $sliderBrush.Dispose()
    $sliderPath.Dispose()
    $shadowBrush.Dispose()
    $sliderShadow.Dispose()
    $toothBrushRight.Dispose()
    $toothBrushLeft.Dispose()
    $trackBrush.Dispose()
    $trackPath.Dispose()
    $panelPen.Dispose()
    $panelPath.Dispose()
    $borderPen.Dispose()
    $bgBrush.Dispose()
    $boxPath.Dispose()
    $g.Dispose()

    if ($size -eq $masterSize) {
        return $master
    }

    $resized = New-Object System.Drawing.Bitmap($size, $size, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $rg = [System.Drawing.Graphics]::FromImage($resized)
    $rg.SmoothingMode = [System.Drawing.Drawing2D.SmoothingMode]::AntiAlias
    $rg.InterpolationMode = [System.Drawing.Drawing2D.InterpolationMode]::HighQualityBicubic
    $rg.PixelOffsetMode = [System.Drawing.Drawing2D.PixelOffsetMode]::HighQuality
    $rg.Clear([System.Drawing.Color]::Transparent)
    $rg.DrawImage($master, 0, 0, $size, $size)
    $rg.Dispose()
    $master.Dispose()
    return $resized
}

# 256x256 PNG 저장
$png256Path = Join-Path $assetsDir "tinyarc.png"
$bmp256 = Render-IconBitmap 256
$bmp256.Save($png256Path, [System.Drawing.Imaging.ImageFormat]::Png)
$bmp256.Dispose()

# 멀티 사이즈 ICO 저장 (16, 24, 32, 48, 64, 256 — PNG 프레임)
$sizes = @(16, 24, 32, 48, 64, 256)
$frames = New-Object System.Collections.Generic.List[byte[]]
foreach ($s in $sizes) {
    $bmp = Render-IconBitmap $s
    $ms = New-Object System.IO.MemoryStream
    $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
    $frames.Add($ms.ToArray())
    $ms.Dispose()
    $bmp.Dispose()
}

$icoPath = Join-Path $assetsDir "tinyarc.ico"
$fs = [System.IO.File]::Open($icoPath, [System.IO.FileMode]::Create, [System.IO.FileAccess]::Write)
$bw = New-Object System.IO.BinaryWriter($fs)
try {
    # ICONDIR
    $bw.Write([uint16]0)
    $bw.Write([uint16]1)
    $bw.Write([uint16]$sizes.Count)

    $offset = 6 + 16 * $sizes.Count
    for ($i = 0; $i -lt $sizes.Count; $i++) {
        $s = $sizes[$i]
        $data = $frames[$i]
        [byte]$dim = if ($s -ge 256) { 0 } else { [byte]$s }
        $bw.Write($dim)               # bWidth
        $bw.Write($dim)               # bHeight
        $bw.Write([byte]0)            # bColorCount
        $bw.Write([byte]0)            # bReserved
        $bw.Write([uint16]1)          # wPlanes
        $bw.Write([uint16]32)         # wBitCount
        $bw.Write([uint32]$data.Length)
        $bw.Write([uint32]$offset)
        $offset += $data.Length
    }

    for ($i = 0; $i -lt $frames.Count; $i++) {
        $bw.Write($frames[$i])
    }
} finally {
    $bw.Dispose()
    $fs.Dispose()
}

Write-Output ("Generated PNG: {0} ({1} bytes)" -f $png256Path, (Get-Item $png256Path).Length)
Write-Output ("Generated ICO: {0} ({1} bytes)" -f $icoPath, (Get-Item $icoPath).Length)
