<#
.SYNOPSIS
    一键编译 HatchyMCL Windows Debug 版本（内置 EasyTier 核心与依赖 DLL，支持查看详细日志）。
.EXAMPLE
    .\build-debug.ps1
.EXAMPLE
    .\build-debug.ps1 -Run
.EXAMPLE
    .\build-debug.ps1 -ForceRedownload -Run
#>
param(
    [string]$EasyTierVersion = "v2.7.1",
    [switch]$ForceRedownload,
    [switch]$Run
)

$ErrorActionPreference = "Stop"
Set-Location -LiteralPath $PSScriptRoot

$etDir = Join-Path $PSScriptRoot "target\easytier-embed"
$embedZip = Join-Path $etDir "easytier-core.zip"
$verStamp = Join-Path $etDir "version.txt"

$needDownload = $ForceRedownload -or (-not (Test-Path -LiteralPath $embedZip))
if (-not $needDownload -and (Test-Path -LiteralPath $verStamp)) {
    $cachedVer = (Get-Content -LiteralPath $verStamp -Raw).Trim()
    if ($cachedVer -ne $EasyTierVersion) {
        $needDownload = $true
    }
}

if ($needDownload) {
    Write-Host "[1/2] 正在下载并打包 EasyTier $EasyTierVersion ..." -ForegroundColor Cyan
    New-Item -ItemType Directory -Force -Path $etDir | Out-Null
    $unpackedDir = Join-Path $etDir "unpacked"
    if (Test-Path -LiteralPath $unpackedDir) {
        Remove-Item -Recurse -Force -LiteralPath $unpackedDir
    }

    $rawZip = Join-Path $etDir "easytier-raw.zip"
    $downloadUrl = "https://github.com/EasyTier/EasyTier/releases/download/$EasyTierVersion/easytier-windows-x86_64-$EasyTierVersion.zip"
    Invoke-WebRequest -Uri $downloadUrl -OutFile $rawZip
    Expand-Archive -Path $rawZip -DestinationPath $unpackedDir -Force

    $coreExe = Get-ChildItem -Path $unpackedDir -Recurse -Filter "easytier-core.exe" | Select-Object -First 1
    if (-not $coreExe) {
        throw "未在下载包中找到 easytier-core.exe"
    }

    $dlls = Get-ChildItem -Path $coreExe.DirectoryName -Filter "*.dll" | ForEach-Object { $_.FullName }
    $bundleFiles = @($coreExe.FullName) + $dlls
    Compress-Archive -Path $bundleFiles -DestinationPath $embedZip -CompressionLevel Optimal -Force
    Set-Content -LiteralPath $verStamp -Value $EasyTierVersion -Encoding ascii
    Write-Host "      已打包内嵌资源：$embedZip" -ForegroundColor Green
} else {
    Write-Host "[1/2] 复用已准备的 EasyTier 内嵌包：$embedZip" -ForegroundColor Green
}

Write-Host "[2/2] 正在编译 HatchyMCL Debug（--features embed-easytier）..." -ForegroundColor Cyan
$env:HATCHY_EMBEDDED_EASYTIER_ZIP = (Resolve-Path -LiteralPath $embedZip).Path
cargo build -p hatchy-ui --features embed-easytier
if ($LASTEXITCODE -ne 0) {
    exit $LASTEXITCODE
}

$exePath = Join-Path $PSScriptRoot "target\debug\hatchy.exe"
if (Test-Path -LiteralPath $exePath) {
    $sizeMb = [math]::Round((Get-Item -LiteralPath $exePath).Length / 1MB, 2)
    Write-Host ""
    Write-Host "Debug 编译完成：$exePath ($sizeMb MB)" -ForegroundColor Green
    if ($Run) {
        Write-Host "正在启动并输出实时日志（RUST_LOG=info,hatchy_core=debug）..." -ForegroundColor Yellow
        $env:RUST_LOG = "info,hatchy_core=debug"
        & $exePath
    }
}
