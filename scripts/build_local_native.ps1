<#
.SYNOPSIS
ローカル端末特化（-C target-cpu=native + release-local + 任意 PGO）または汎用 x86-64
（-GenericCpu + -Profile release）で ytb-gpui（yt-browser）と ytb-player をビルドする補助スクリプト。

.DESCRIPTION
既定では公開リリース・CI 用の [profile.release]（汎用 x86-64・M1 20 MiB 制約）を変更せず、
ローカル実機向けに opt-level=3 / lto="fat" / -C target-cpu=native（[profile.release-local]）で最適化する。
-GenericCpu を指定すると -C target-cpu=native を付与せず汎用 x86-64 向けとし、
-Profile release と組み合わせてローカル汎用 PGO（yt-browser / ytb-player 両方の .profraw を収集）
の実験・効果計測にも利用できる。
-PgoDataDir を指定すると PGO（-C profile-use）を有効化し、
-PgoGenerate を指定すると計測用バイナリ（-C profile-generate）を出力する（既存 .profraw は掃討）。
YTB_TWITCH_CLIENT_ID は既存環境変数を最優先し、未設定（空・空白のみを含む）の場合のみ
リポジトリ直下の .env.local（次点で .env）からビルド中だけ読み込み、finally で元の状態へ復元する
（値はログへ出力せず、設定済み / 未設定と読込元のみ表示）。
#>

[CmdletBinding()]
param(
    [switch]$PgoGenerate,
    [string]$PgoDataDir = "",
    [switch]$GenericCpu,
    [ValidateSet("release-local", "release")]
    [string]$Profile = "release-local",
    [string]$FfmpegDir = "",
    [string]$LibclangPath = ""
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$RepoRoot = Resolve-Path (Join-Path $PSScriptRoot "..")
$savedEnv = @{
    FFMPEG_DIR              = $env:FFMPEG_DIR
    PATH                    = $env:PATH
    LIBCLANG_PATH           = $env:LIBCLANG_PATH
    RUSTFLAGS               = $env:RUSTFLAGS
    CARGO_ENCODED_RUSTFLAGS = $env:CARGO_ENCODED_RUSTFLAGS
    YTB_TWITCH_CLIENT_ID    = [Environment]::GetEnvironmentVariable("YTB_TWITCH_CLIENT_ID", "Process")
}

function Read-DotEnvValue {
    param(
        [Parameter(Mandatory = $true)]
        [string]$FilePath,
        [Parameter(Mandatory = $true)]
        [string]$Name
    )
    if (-not (Test-Path -LiteralPath $FilePath -PathType Leaf)) {
        return $null
    }
    $utf8NoBom = [System.Text.UTF8Encoding]::new($false)
    $lines = [System.IO.File]::ReadAllLines($FilePath, $utf8NoBom)
    $pattern = '^\s*(?:export\s+)?' + [regex]::Escape($Name) + '\s*=\s*(.*)$'
    $resolved = $null
    for ($i = 0; $i -lt $lines.Count; $i++) {
        $line = $lines[$i]
        if ($i -eq 0 -and $line.Length -gt 0 -and $line[0] -eq [char]0xFEFF) {
            $line = $line.Substring(1)
        }
        if ([string]::IsNullOrWhiteSpace($line) -or $line.TrimStart().StartsWith('#', [System.StringComparison]::Ordinal)) {
            continue
        }
        if ($line -cmatch $pattern) {
            $rawVal = $Matches[1].Trim()
            if ($rawVal.StartsWith('"', [System.StringComparison]::Ordinal)) {
                if ($rawVal -cmatch '^"([^"]*)"(?:\s+#.*)?$') {
                    $val = $Matches[1]
                } else {
                    $val = $rawVal
                }
            } elseif ($rawVal.StartsWith("'", [System.StringComparison]::Ordinal)) {
                if ($rawVal -cmatch "^'([^']*)'(?:\s+#.*)?$") {
                    $val = $Matches[1]
                } else {
                    $val = $rawVal
                }
            } else {
                $val = ($rawVal -replace '\s+#.*$', '').Trim()
            }
            $val = $val.Trim()
            if ([string]::IsNullOrWhiteSpace($val)) {
                $resolved = $null
            } else {
                $resolved = $val
            }
        }
    }
    return $resolved
}

function Find-LlvmProfdata {
    $cmd = Get-Command llvm-profdata -ErrorAction SilentlyContinue
    if ($cmd) {
        return $cmd.Source
    }
    $sysroot = (& rustc --print sysroot).Trim()
    if ($sysroot) {
        $candidates = @(Get-ChildItem -Path (Join-Path $sysroot "lib\rustlib") -Filter "llvm-profdata.exe" -Recurse -ErrorAction SilentlyContinue)
        if ($candidates.Count -gt 0) {
            return $candidates[0].FullName
        }
    }
    foreach ($dir in @("C:\Program Files\LLVM\bin", "$env:LOCALAPPDATA\Programs\LLVM\bin")) {
        $candidate = Join-Path $dir "llvm-profdata.exe"
        if (Test-Path $candidate) {
            return $candidate
        }
    }
    throw "llvm-profdata が見つかりません。rustup component add llvm-tools または LLVM のインストールが必要です。"
}

# 相対パス指定は呼び出し元の作業ディレクトリ基準で検証・絶対パス化する
if ($FfmpegDir) {
    if (-not (Test-Path -LiteralPath $FfmpegDir -PathType Container)) {
        throw "指定された -FfmpegDir が存在しないかディレクトリではありません: $FfmpegDir"
    }
    $FfmpegDir = (Resolve-Path -LiteralPath $FfmpegDir).ProviderPath
}
if ($LibclangPath) {
    # clang-sys はディレクトリと共有ライブラリ（.dll）の直接指定の双方を受け付ける
    $isDir = Test-Path -LiteralPath $LibclangPath -PathType Container
    $isFile = Test-Path -LiteralPath $LibclangPath -PathType Leaf
    if (-not $isDir -and -not $isFile) {
        throw "指定された -LibclangPath が存在しません: $LibclangPath"
    }
    $resolvedLibclang = (Resolve-Path -LiteralPath $LibclangPath).ProviderPath
    if (
        $isFile -and
        -not ([System.IO.Path]::GetExtension($resolvedLibclang).Equals(".dll", [System.StringComparison]::OrdinalIgnoreCase))
    ) {
        throw "指定された -LibclangPath はディレクトリまたは .dll ファイルである必要があります: $LibclangPath"
    }
    $LibclangPath = $resolvedLibclang
}

Push-Location $RepoRoot
try {
    if (-not $FfmpegDir) {
        $defaultFfmpeg = Join-Path $RepoRoot ".ffmpeg-cache\windows\ffmpeg"
        if (Test-Path -LiteralPath $defaultFfmpeg -PathType Container) {
            $FfmpegDir = (Resolve-Path -LiteralPath $defaultFfmpeg).ProviderPath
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

    $flags = @()
    if (-not $GenericCpu) {
        $flags += @("-C", "target-cpu=native")
    }
    if ($PgoGenerate) {
        $genDir = if ($PgoDataDir) { $PgoDataDir } else { Join-Path $RepoRoot "target\pgo-data" }
        New-Item -ItemType Directory -Force $genDir | Out-Null
        $genDir = (Resolve-Path $genDir).Path
        Get-ChildItem -Path $genDir -File -ErrorAction SilentlyContinue | Where-Object { $_.Extension -eq ".profraw" -or $_.Name -eq "merged.profdata" } | Remove-Item -Force -ErrorAction SilentlyContinue
        $flags += @("-C", "profile-generate=$genDir")
        Write-Host "[build_local_native] PGO generate mode: $genDir"
    } elseif ($PgoDataDir) {
        if (-not (Test-Path $PgoDataDir)) {
            throw "PGO プロファイルが見つかりません: $PgoDataDir"
        }
        $resolvedPgo = (Resolve-Path $PgoDataDir).Path
        $profdataPath = $resolvedPgo
        if (Test-Path $resolvedPgo -PathType Container) {
            $profrawFiles = @(Get-ChildItem -Path $resolvedPgo -Filter "*.profraw" -File)
            if ($profrawFiles.Count -eq 0) {
                throw "PGO ディレクトリに *.profraw が見つかりません: $resolvedPgo"
            }
            $profdataPath = Join-Path $resolvedPgo "merged.profdata"
            $llvmProfdata = Find-LlvmProfdata
            Write-Host "[build_local_native] llvm-profdata merge -> $profdataPath ($($profrawFiles.Count) files)"
            & $llvmProfdata merge -o $profdataPath @($profrawFiles | ForEach-Object { $_.FullName })
            if ($LASTEXITCODE -ne 0) {
                throw "llvm-profdata merge が終了コード $LASTEXITCODE で失敗しました。"
            }
        }
        $flags += @("-C", "profile-use=$profdataPath", "-C", "llvm-args=-pgo-warn-missing-function")
        Write-Host "[build_local_native] PGO use mode: $profdataPath"
    }

    # パスに空白が含まれても破損しないよう CARGO_ENCODED_RUSTFLAGS（0x1f 区切り）を使用する。
    Remove-Item Env:RUSTFLAGS -ErrorAction SilentlyContinue
    if ($flags.Count -gt 0) {
        $env:CARGO_ENCODED_RUSTFLAGS = ($flags -join [char]0x1f)
        Write-Host "[build_local_native] CARGO_ENCODED_RUSTFLAGS=$($flags -join ' ')"
    } else {
        Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue
        Write-Host "[build_local_native] CARGO_ENCODED_RUSTFLAGS=(unset; generic CPU)"
    }

    if (-not [string]::IsNullOrWhiteSpace($env:YTB_TWITCH_CLIENT_ID)) {
        Write-Host "[build_local_native] YTB_TWITCH_CLIENT_ID: 設定済み（環境変数）"
    } else {
        $twitchClientIdSource = $null
        $twitchClientIdValue = $null
        foreach ($envFileName in @(".env.local", ".env")) {
            $envFilePath = Join-Path $RepoRoot $envFileName
            $candidate = Read-DotEnvValue -FilePath $envFilePath -Name "YTB_TWITCH_CLIENT_ID"
            if (-not [string]::IsNullOrWhiteSpace($candidate)) {
                $twitchClientIdValue = $candidate
                $twitchClientIdSource = $envFileName
                break
            }
        }
        if ($null -ne $twitchClientIdValue) {
            [Environment]::SetEnvironmentVariable("YTB_TWITCH_CLIENT_ID", $twitchClientIdValue, "Process")
            Write-Host "[build_local_native] YTB_TWITCH_CLIENT_ID: 設定済み（$twitchClientIdSource）"
        } else {
            Write-Host "[build_local_native] YTB_TWITCH_CLIENT_ID: 未設定"
        }
    }

    & cargo build --profile $Profile --locked -p ytb-player -p ytb-gpui
    if ($LASTEXITCODE -ne 0) {
        throw "cargo build --profile $Profile が終了コード $LASTEXITCODE で失敗しました。"
    }

    Write-Host "[build_local_native] ビルド完了:"
    Write-Host "  target\$Profile\yt-browser.exe"
    Write-Host "  target\$Profile\ytb-player.exe"
} finally {
    foreach ($key in $savedEnv.Keys) {
        if ($null -eq $savedEnv[$key]) {
            Remove-Item "Env:$key" -ErrorAction SilentlyContinue
        } else {
            Set-Item "Env:$key" $savedEnv[$key]
        }
    }
    Pop-Location
}
