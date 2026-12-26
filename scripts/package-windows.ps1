param(
    [string]$Version = "v0.2.0",
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"
$root = Split-Path -Parent $PSScriptRoot
Push-Location $root

try {
    if (-not $SkipBuild) {
        Write-Host "Building rbit (release)..."
        cargo build --release
        if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed" }
    }

    $exePath = Join-Path $root "target\release\rbit.exe"
    if (-not (Test-Path $exePath)) {
        throw "Release binary not found at $exePath"
    }

    $distRoot = Join-Path $root "dist"
    $stageDir = Join-Path $distRoot "rbit"
    $zipName = "rbit-$Version-windows-x86_64-portable.zip"
    $zipPath = Join-Path $distRoot $zipName

    if (Test-Path $stageDir) { Remove-Item $stageDir -Recurse -Force }
    if (Test-Path $zipPath) { Remove-Item $zipPath -Force }
    New-Item -ItemType Directory -Path $stageDir -Force | Out-Null
    New-Item -ItemType Directory -Path (Join-Path $stageDir "data") -Force | Out-Null
    New-Item -ItemType Directory -Path (Join-Path $stageDir "downloads") -Force | Out-Null
    New-Item -ItemType Directory -Path (Join-Path $stageDir "tools") -Force | Out-Null

    Copy-Item $exePath (Join-Path $stageDir "rbit.exe") -Force
    Copy-Item (Join-Path $root "LICENSE") (Join-Path $stageDir "LICENSE") -Force
    Copy-Item (Join-Path $root "README.md") (Join-Path $stageDir "README.md") -Force
    Copy-Item (Join-Path $root "browser-extension") (Join-Path $stageDir "browser-extension") -Recurse -Force
    Set-Content -Path (Join-Path $stageDir "portable.flag") -Value "portable=true" -Encoding UTF8

    # Generate clean 64x64 Windows .ico icon for shortcuts
    Add-Type -AssemblyName System.Drawing
    $size = 64
    $bmp = New-Object System.Drawing.Bitmap($size, $size, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    for ($y = 0; $y -lt $size; $y++) {
        for ($x = 0; $x -lt $size; $x++) {
            $fx = $x + 0.5
            $fy = $y + 0.5
            $r = 14.0
            $cx = [Math]::Abs($fx - 32.0) - (32.0 - $r)
            $cy = [Math]::Abs($fy - 32.0) - (32.0 - $r)
            $dx = [Math]::Max($cx, 0.0)
            $dy = [Math]::Max($cy, 0.0)
            $dist = [Math]::Sqrt($dx * $dx + $dy * $dy) + [Math]::Min([Math]::Max($cx, $cy), 0.0) - $r
            if ($dist -gt 0.7) { continue }
            $alpha = [int]([Math]::Max(0.0, [Math]::Min(1.0, (0.7 - $dist) / 1.4)) * 255)
            $t = ($fx + $fy) / 128.0
            $cr = [int](24 + $t * 22)
            $cg = [int](112 + $t * 88)
            $cb = [int](232 - $t * 38)

            $inShaft = ($fx -ge 26.0 -and $fx -le 38.0 -and $fy -ge 13.0 -and $fy -le 35.0)
            $inHead = ($fy -ge 31.0 -and $fy -le 45.0 -and [Math]::Abs($fx - 32.0) -le (45.0 - $fy) * 1.15)
            $inBar = ($fx -ge 17.0 -and $fx -le 47.0 -and $fy -ge 48.0 -and $fy -le 53.2)
            if ($inShaft -or $inHead -or $inBar) {
                $cr = 250; $cg = 253; $cb = 255
            }
            $bmp.SetPixel($x, $y, [System.Drawing.Color]::FromArgb($alpha, $cr, $cg, $cb))
        }
    }
    $ms = New-Object System.IO.MemoryStream
    $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
    $pngBytes = $ms.ToArray()
    $ms.Dispose()
    $bmp.Dispose()

    $icoStream = New-Object System.IO.MemoryStream
    $bw = New-Object System.IO.BinaryWriter($icoStream)
    $bw.Write([UInt16]0)
    $bw.Write([UInt16]1)
    $bw.Write([UInt16]1)
    $bw.Write([Byte]64)
    $bw.Write([Byte]64)
    $bw.Write([Byte]0)
    $bw.Write([Byte]0)
    $bw.Write([UInt16]1)
    $bw.Write([UInt16]32)
    $bw.Write([UInt32]$pngBytes.Length)
    $bw.Write([UInt32]22)
    $bw.Write($pngBytes)
    $bw.Flush()
    [System.IO.File]::WriteAllBytes((Join-Path $stageDir "rbit.ico"), $icoStream.ToArray())
    $bw.Dispose()
    $icoStream.Dispose()

    Compress-Archive -Path $stageDir -DestinationPath $zipPath -CompressionLevel Optimal -Force
    Write-Host "Packaged portable archive: $zipPath ($((Get-Item $zipPath).Length) bytes)"
}
finally {
    Pop-Location
}
