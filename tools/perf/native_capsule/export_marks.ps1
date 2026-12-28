#requires -Version 7.0
# Run once on Windows. Copy both raw marks to the test directory on each OS.
# Build with cargo build --release -p cbx-host --features perf-probe --example capsule_host
# Windows: cl /O1 /MT /std:c17 chip.c user32.lib gdi32.lib
# Linux: cc -Os chip.c -lX11 -lXext -o chip
# macOS: clang -Os -x objective-c -fobjc-arc chip.c -framework AppKit -framework QuartzCore -o chip
# From the test directory, use a fresh fixture path and a dedicated desktop:
# printf 'l\nd\nx\nq\n' | ./capsule_host fresh | ./chip --probe
# Run ./chip --frames separately to compare raw pixels without affecting I/O.
param([Parameter(Mandatory)][string]$Destination)
$ErrorActionPreference = 'Stop'
if (!$IsWindows) { throw 'Export marks on Windows.' }
Add-Type -AssemblyName System.Drawing
$folder = New-Item -ItemType Directory -Path $Destination
foreach ($theme in 'light', 'night') {
    $source = Join-Path $PSScriptRoot "../../../assets/brand/capsule_mark_${theme}_128.png"
    $bitmap = [System.Drawing.Bitmap]::new($source)
    try {
        if ($bitmap.Width -ne 128 -or $bitmap.Height -ne 128) { throw 'Unexpected mark size' }
        $file = [IO.File]::Open((Join-Path $folder.FullName "$theme.bgra"), [IO.FileMode]::CreateNew)
        $writer = [IO.BinaryWriter]::new($file)
        try {
            for ($y = 0; $y -lt 128; $y++) {
                for ($x = 0; $x -lt 128; $x++) {
                    $writer.Write($bitmap.GetPixel($x, $y).ToArgb())
                }
            }
        } finally { $writer.Dispose() }
    } finally { $bitmap.Dispose() }
}
