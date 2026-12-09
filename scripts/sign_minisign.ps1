#Requires -Version 5.1
<#
.SYNOPSIS
既存 TAURI_SIGNING_PRIVATE_KEY 互換の minisign 署名（Base64 エンコードされた .sig）を生成する。

.DESCRIPTION
環境変数 TAURI_SIGNING_PRIVATE_KEY（Base64 化された minisign 秘密鍵テキストまたは生テキスト）と
任意の TAURI_SIGNING_PRIVATE_KEY_PASSWORD を受け取り、公式 minisign 0.12（SHA-256 ピン留め）を
用いて対象ファイルへ prehashed（-H）署名を付与する。
生成された 4 行の minisign 署名を Base64 エンコードして ytb-core::updater::decode_signature 互換の
.sig ファイルへ書き出す。一時秘密鍵とパスワード入力ファイルは finally で確実にゼロ上書き削除する。
#>
param(
    [Parameter(Mandatory = $true)]
    [string]$TargetFile,

    [string]$OutputSigFile = '',

    [string]$MinisignPath = ''
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$MINISIGN_VERSION = '0.12'
$MINISIGN_URL = "https://github.com/jedisct1/minisign/releases/download/$MINISIGN_VERSION/minisign-$MINISIGN_VERSION-win64.zip"
$MINISIGN_ZIP_SHA256 = '37B600344E20C19314B2E82813DB2BFDCC408B77B876F7727889DBD46D539479'
$MINISIGN_EXE_SHA256 = '5535BE9E4E123831EBE6EF324AAFE9DDE507015C176191F9E20C3AD60567F9E1'

$utf8NoBom = [System.Text.UTF8Encoding]::new($false)
$workDir = ''
$keyPath = ''
$pwPath = ''

function Remove-SecretFile {
    param([string]$Path)
    if ([string]::IsNullOrEmpty($Path) -or -not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        return
    }
    try {
        $len = (Get-Item -LiteralPath $Path).Length
        if ($len -gt 0) {
            [System.IO.File]::WriteAllBytes($Path, (New-Object byte[] $len))
        }
        Remove-Item -LiteralPath $Path -Force
    } catch {
        Write-Warning "秘密一時ファイルの削除に失敗しました: $($_.Exception.Message)"
    }
}

try {
    if ([string]::IsNullOrWhiteSpace($TargetFile) -or -not (Test-Path -LiteralPath $TargetFile -PathType Leaf)) {
        throw "minisign 署名対象ファイルが見つかりません: $TargetFile"
    }
    $resolvedTarget = (Resolve-Path -LiteralPath $TargetFile).ProviderPath
    if ([string]::IsNullOrWhiteSpace($OutputSigFile)) {
        $OutputSigFile = "$resolvedTarget.sig"
    }

    $rawKey = $env:TAURI_SIGNING_PRIVATE_KEY
    if ([string]::IsNullOrWhiteSpace($rawKey)) {
        throw "環境変数 TAURI_SIGNING_PRIVATE_KEY が未設定です。"
    }
    $password = if ($null -eq $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD) { '' } else { [string]$env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD }

    $trimmedKey = $rawKey.Trim()
    $keyText = ''
    if ($trimmedKey.StartsWith('untrusted comment:')) {
        $keyText = $trimmedKey
    } else {
        $decodedBytes = [Convert]::FromBase64String($trimmedKey)
        try {
            $keyText = $utf8NoBom.GetString($decodedBytes)
        } finally {
            [Array]::Clear($decodedBytes, 0, $decodedBytes.Length)
        }
    }
    $keyText = ($keyText -replace "`r`n", "`n").TrimEnd("`n") + "`n"
    if (-not $keyText.StartsWith('untrusted comment:')) {
        throw "TAURI_SIGNING_PRIVATE_KEY の形式が不正です（minisign 秘密鍵テキストまたはその Base64 が必要）。"
    }

    $tempRoot = if (-not [string]::IsNullOrWhiteSpace($env:RUNNER_TEMP)) {
        $env:RUNNER_TEMP
    } else {
        [System.IO.Path]::GetTempPath()
    }
    $workDir = Join-Path $tempRoot ("minisign-" + [guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $workDir -Force | Out-Null

    $minisignExe = ''
    if (-not [string]::IsNullOrWhiteSpace($MinisignPath)) {
        if (-not (Test-Path -LiteralPath $MinisignPath -PathType Leaf)) {
            throw "指定された MinisignPath が見つかりません: $MinisignPath"
        }
        $minisignExe = (Resolve-Path -LiteralPath $MinisignPath).ProviderPath
    } else {
        $cmd = Get-Command 'minisign.exe' -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($null -ne $cmd -and -not [string]::IsNullOrWhiteSpace($cmd.Source) -and (Test-Path -LiteralPath $cmd.Source -PathType Leaf)) {
            $pathHash = (Get-FileHash -LiteralPath $cmd.Source -Algorithm SHA256).Hash.ToUpperInvariant()
            if ($pathHash -eq $MINISIGN_EXE_SHA256) {
                $minisignExe = $cmd.Source
            } else {
                Write-Warning "PATH 上の minisign.exe ($($cmd.Source)) は期待 SHA-256 と一致しないため使用せず、ピン留め済み公式バイナリを取得します。"
            }
        }
        if ([string]::IsNullOrWhiteSpace($minisignExe)) {
            $zipPath = Join-Path $workDir "minisign-$MINISIGN_VERSION-win64.zip"
            $extractDir = Join-Path $workDir 'minisign-bin'
            Write-Host "公式 minisign $MINISIGN_VERSION (win64) を取得・SHA-256 検証します..."
            [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
            Invoke-WebRequest -Uri $MINISIGN_URL -OutFile $zipPath -UseBasicParsing
            $actualHash = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToUpperInvariant()
            if ($actualHash -ne $MINISIGN_ZIP_SHA256) {
                throw "minisign アーカイブの SHA-256 が一致しません (actual=$actualHash, expected=$MINISIGN_ZIP_SHA256)。"
            }
            Expand-Archive -LiteralPath $zipPath -DestinationPath $extractDir -Force
            $candidate = Join-Path $extractDir 'minisign-win64\x86_64\minisign.exe'
            if (-not (Test-Path -LiteralPath $candidate -PathType Leaf)) {
                throw "展開した minisign アーカイブ内に x86_64\minisign.exe が見つかりません。"
            }
            $exeHash = (Get-FileHash -LiteralPath $candidate -Algorithm SHA256).Hash.ToUpperInvariant()
            if ($exeHash -ne $MINISIGN_EXE_SHA256) {
                throw "展開した minisign.exe の SHA-256 が一致しません (actual=$exeHash, expected=$MINISIGN_EXE_SHA256)。"
            }
            $minisignExe = $candidate
        }
    }

    $keyPath = Join-Path $workDir 'signing.key'
    $pwPath = Join-Path $workDir 'stdin.in'
    $rawSigPath = Join-Path $workDir 'output.minisig'
    $stdoutPath = Join-Path $workDir 'stdout.txt'
    $stderrPath = Join-Path $workDir 'stderr.txt'

    $keyBytes = $utf8NoBom.GetBytes($keyText)
    try {
        [System.IO.File]::WriteAllBytes($keyPath, $keyBytes)
    } finally {
        [Array]::Clear($keyBytes, 0, $keyBytes.Length)
    }

    # .NET Process.StandardInput は Console.InputEncoding により BOM を混入し得るため、
    # Start-Process -RedirectStandardInput で BOM なし生バイト列を渡す。
    $pwBytes = $utf8NoBom.GetBytes($password + "`n")
    try {
        [System.IO.File]::WriteAllBytes($pwPath, $pwBytes)
    } finally {
        [Array]::Clear($pwBytes, 0, $pwBytes.Length)
    }

    Write-Host "minisign 署名を実行中: $(Split-Path -Leaf $resolvedTarget)"
    $argList = @(
        '-S',
        '-H',
        '-s', "`"$keyPath`"",
        '-m', "`"$resolvedTarget`"",
        '-x', "`"$rawSigPath`""
    )
    $proc = Start-Process -FilePath $minisignExe `
        -ArgumentList $argList `
        -RedirectStandardInput $pwPath `
        -RedirectStandardOutput $stdoutPath `
        -RedirectStandardError $stderrPath `
        -NoNewWindow `
        -PassThru

    $null = $proc.Handle
    if (-not $proc.WaitForExit(60000)) {
        try { $proc.Kill() } catch {}
        throw "minisign 署名が 60 秒以内に完了しませんでした。"
    }
    if ($proc.ExitCode -ne 0) {
        $errSummary = ''
        if (Test-Path -LiteralPath $stderrPath -PathType Leaf) {
            $errSummary = ([System.IO.File]::ReadAllText($stderrPath, $utf8NoBom)).Trim()
        }
        throw "minisign 署名が終了コード $($proc.ExitCode) で失敗しました: $errSummary"
    }
    if (-not (Test-Path -LiteralPath $rawSigPath -PathType Leaf)) {
        throw "minisign 署名出力ファイルが生成されませんでした。"
    }

    $rawSigText = ([System.IO.File]::ReadAllText($rawSigPath, $utf8NoBom) -replace "`r`n", "`n").TrimEnd("`n") + "`n"
    $rawSigBytes = $utf8NoBom.GetBytes($rawSigText)
    $sigB64 = [Convert]::ToBase64String($rawSigBytes)
    if ([string]::IsNullOrWhiteSpace($sigB64)) {
        throw "生成された Base64 署名が空です。"
    }

    $outParent = Split-Path -Parent $OutputSigFile
    if (-not [string]::IsNullOrWhiteSpace($outParent) -and -not (Test-Path -LiteralPath $outParent)) {
        New-Item -ItemType Directory -Path $outParent -Force | Out-Null
    }
    [System.IO.File]::WriteAllText($OutputSigFile, $sigB64, $utf8NoBom)
    Write-Host "minisign 署名を出力しました: $(Split-Path -Leaf $OutputSigFile)"
    $global:LASTEXITCODE = 0
} finally {
    Remove-SecretFile -Path $keyPath
    Remove-SecretFile -Path $pwPath
    if (-not [string]::IsNullOrEmpty($workDir) -and (Test-Path -LiteralPath $workDir)) {
        try {
            Remove-Item -LiteralPath $workDir -Recurse -Force
        } catch {
            Write-Warning "minisign 一時ディレクトリの削除に失敗しました: $($_.Exception.Message)"
        }
    }
}