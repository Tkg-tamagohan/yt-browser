<#
.SYNOPSIS
ローカル端末特化（-C target-cpu=native + release-local + 任意 PGO）で
ytb-gpui（yt-browser）と ytb-player をビルドする補助スクリプト。

.DESCRIPTION
公開リリース・CI 用の [profile.release]（汎用 x86-64・M1 20 MiB 制約）を変更せず、
ローカル実機向けに opt-level=3 / lto="fat" / -C target-cpu=native で最適化する。
-PgoDataDir を指定すると PGO（-C profile-use）を有効化し、
-PgoGenerate を指定すると計測用バイナリ（-C profile-generate）を出力する。
#>

[CmdletBinding()]
param(
    [switch]$PgoGenerate,
    [string]$PgoDataDir = "",
    [string]$FfmpegDir = "",
    [string]$LibclangPath = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
Push-Location $RepoRoot
try {
    if (-not $FfmpegDir) {
        $defaultFfmpeg = Join-Path $RepoRoot ".ffmpeg-cache\windows\ffmpeg"
        if (Test-Path $defaultFfmpeg) {
            $FfmpegDir = (Resolve-Path $defaultFfmpeg).Path
        }
    }
    if ($FfmpegDir) {
        $env:FFMPEG_DIR = $FfmpegDir
        $env:PATH = "$FfmpegDir\bin;$env:PATH"
    }
    if ($LibclangPath) {
        $env:LIBCLANG_PATH = $LibclangPath
    } elseif (-not $env:LIBCLANG_PATH) {
        foreach ($candidate in @(
            "C:\Program Files\LLVM\bin",
            "$env:LOCALAPPDATA\Programs\LLVM\bin"
        )) {
            if (Test-Path (Join-Path $candidate "libclang.dll")) {
                $env:LIBCLANG_PATH = $candidate
                break
            }
        }
    }

    $flags = @("-C target-cpu=native")
    if ($PgoGenerate) {
        $genDir = if ($PgoDataDir) { $PgoDataDir } else { Join-Path $RepoRoot "target\pgo-data" }
        New-Item -ItemType Directory -Force $genDir | Out-Null
        $flags += "-C profile-generate=$genDir"
        Write-Host "[build_local_native] PGO generate mode: $genDir"
    } elseif ($PgoDataDir) {
        if (-not (Test-Path $PgoDataDir)) {
            throw "PGO プロファイルが見つかりません: $PgoDataDir"
        }
        $flags += "-C profile-use=$PgoDataDir"
        $flags += "-C llvm-args=-pgo-warn-missing-function"
        Write-Host "[build_local_native] PGO use mode: $PgoDataDir"
    }

    $env:RUSTFLAGS = ($flags -join " ")
    Write-Host "[build_local_native] RUSTFLAGS=$($env:RUSTFLAGS)"

    & cargo build --profile release-local --locked -p ytb-player -p ytb-gpui
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --profile release-local が終了コード $LASTEXITCODE で失敗しました。"
    }

    Write-Host "[build_local_native] ビルド完了:"
    Write-Host "  target\release-local\yt-browser.exe"
    Write-Host "  target\release-local\ytb-player.exe"
} finally {
    Pop-Location
}
