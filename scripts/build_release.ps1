param(
  [switch]$IncludeChineseSearch
)

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
Set-Location $root

$cargo = if ($env:CARGO_HOME -and (Test-Path (Join-Path $env:CARGO_HOME 'bin\cargo.exe'))) {
  Join-Path $env:CARGO_HOME 'bin\cargo.exe'
} else {
  'cargo'
}

Write-Host "[1/3] Building picdiet.exe (release)..." -ForegroundColor Cyan
& $cargo build --release
if ($LASTEXITCODE -ne 0) { throw "cargo build failed" }

Write-Host "[2/3] Assembling portable dist/PicDiet..." -ForegroundColor Cyan
$dist = Join-Path $root 'dist\PicDiet'
if (Test-Path $dist) { Remove-Item $dist -Recurse -Force }
New-Item -ItemType Directory -Path (Join-Path $dist 'models') -Force | Out-Null

Copy-Item (Join-Path $root 'target\release\picdiet.exe') $dist
Copy-Item (Join-Path $root 'README.md') $dist
Copy-Item (Join-Path $root 'LICENSE') $dist
Copy-Item (Join-Path $root 'models\README.md') (Join-Path $dist 'models')

# Copy ONNX Runtime + DirectML DLLs if present
foreach ($dll in @('onnxruntime.dll', 'DirectML.dll', 'onnxruntime_providers_shared.dll')) {
  $src = Join-Path $root $dll
  if (Test-Path $src) { Copy-Item $src $dist }
}

# Copy tiny 7MB / 4MB vision models if present
foreach ($m in @('student_fp16.onnx', 'student_int8.onnx')) {
  $src = Join-Path $root "models\$m"
  if (Test-Path $src) { Copy-Item $src (Join-Path $dist 'models') }
}

if ($IncludeChineseSearch) {
  foreach ($m in @('text_pruned_int8.onnx', 'pruned_tokenizer.json')) {
    $src = Join-Path $root "models\$m"
    if (Test-Path $src) { Copy-Item $src (Join-Path $dist 'models') }
  }
}

$zipName = if ($IncludeChineseSearch) { 'PicDiet-win64-full-search.zip' } else { 'PicDiet-win64-lite.zip' }
$zipPath = Join-Path $root "dist\$zipName"
if (Test-Path $zipPath) { Remove-Item $zipPath -Force }

Write-Host "[3/3] Creating $zipPath..." -ForegroundColor Cyan
Compress-Archive -Path "$dist\*" -DestinationPath $zipPath -CompressionLevel Optimal

$distMB = [math]::Round(((Get-ChildItem $dist -Recurse -File | Measure-Object Length -Sum).Sum / 1MB), 2)
$zipMB  = [math]::Round(((Get-Item $zipPath).Length / 1MB), 2)
Write-Host "`nDone! Unpacked: $distMB MB | ZIP: $zipMB MB -> $zipPath" -ForegroundColor Green
