#Requires -Version 5.1
<#
.SYNOPSIS
ci.yml の windows ジョブおよびローカル環境で Windows 署名補助スクリプト群を検証する。

.DESCRIPTION
Secrets・管理者権限なしで実行可能な PowerShell 5.1 構文・BOM 検査、正常系署名検証、
未署名 PE 拒否、NSIS アンインストーラ署名失敗・欠落検出、複数証明書 PFX 事前拒否を検証する。

テスト ID:
  WIN-SIGN-01: 全 Windows 署名 PowerShell スクリプトの UTF-8 BOM と PowerShell 5.1 構文検査
  WIN-SIGN-02: sign_windows.ps1 の CODE_SIGN_CERT_THUMBPRINT 未設定拒否
  WIN-SIGN-03: sign_windows.ps1 の CODE_SIGN_CERT_THUMBPRINT 形式不正拒否
  WIN-SIGN-04: 有効な未署名 Windows PE 実行ファイルに対する verify_windows_signature.ps1 の未署名拒否
  WIN-SIGN-05: 実 SHA-256 署名済みバイナリ（Windows SDK signtool.exe）に対する verify_windows_signature.ps1 正常検証
  WIN-SIGN-06: ExpectedThumbprint 不一致時の verify_windows_signature.ps1 拒否
  WIN-SIGN-07: NSIS アンインストーラ署名失敗が監査ログ経由で検出・拒否されること
  WIN-SIGN-08: NSIS アンインストーラ署名キャプチャ欠落・未署名キャプチャ拒否と正常通過
  WIN-SIGN-09: 複数証明書・秘密鍵なし PFX が Import-PfxCertificate 呼び出し前に拒否され、有効秘密鍵 PFX のみ通過すること
  WIN-SIGN-10: cleanup_windows_signing.ps1 が残存 codesign-* と一時 .pfx を掃討すること
  WIN-SIGN-11: verify_windows_signature.ps1 -TrustCertPath が検証失敗時でも元エラーを保ったまま一時ルート証明書を削除すること
  WIN-SIGN-12: sign_minisign.ps1 の未設定・不正形式拒否、残存 minisign-* 掃討、および minisign 利用可能時の実署名検証
  WIN-SIGN-13: build_and_sign_windows.ps1 -DryRun の本番環境変数混入拒否と使い捨て鍵生成・EphemeralKeySet 通過検証
  WIN-SIGN-14: build_local_native.ps1 の YTB_TWITCH_CLIENT_ID 環境変数優先・.env.local/.env フォールバック・値非出力・finally 復元検証
#>
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$utf8NoBom = [System.Text.UTF8Encoding]::new($false)
$repoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..')).ProviderPath

function Invoke-PsScript {
    param(
        [Parameter(Mandatory = $true)]
        [string]$ScriptPath,
        [string[]]$ScriptArgs = @(),
        [hashtable]$EnvOverrides = @{}
    )

    $savedEnv = @{}
    foreach ($k in $EnvOverrides.Keys) {
        $existing = [Environment]::GetEnvironmentVariable($k, 'Process')
        $savedEnv[$k] = $existing
        $val = $EnvOverrides[$k]
        if ($null -eq $val) {
            [Environment]::SetEnvironmentVariable($k, $null, 'Process')
        } else {
            [Environment]::SetEnvironmentVariable($k, [string]$val, 'Process')
        }
    }

    $prevPref = $ErrorActionPreference
    try {
        $ErrorActionPreference = 'Continue'
        $cmdArgs = @('-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', $ScriptPath) + $ScriptArgs
        $lines = @(& powershell.exe @cmdArgs 2>&1)
        $exitCode = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prevPref
        foreach ($k in $savedEnv.Keys) {
            [Environment]::SetEnvironmentVariable($k, $savedEnv[$k], 'Process')
        }
    }

    return [pscustomobject]@{
        ExitCode = $exitCode
        Output   = ($lines | ForEach-Object { $_.ToString() }) -join [Environment]::NewLine
    }
}

# WIN-SIGN-01: 全 Windows 署名 PowerShell スクリプトの UTF-8 BOM と PowerShell 5.1 構文検査
$psScripts = @(
    'scripts\sign_windows.ps1',
    'scripts\sign_minisign.ps1',
    'scripts\verify_windows_signature.ps1',
    'scripts\build_and_sign_windows.ps1',
    'scripts\cleanup_windows_signing.ps1',
    'scripts\build_local_native.ps1',
    'scripts\test_windows_signing_ci.ps1'
)
foreach ($rel in $psScripts) {
    $full = Join-Path $repoRoot $rel
    if (-not (Test-Path -LiteralPath $full -PathType Leaf)) {
        throw "[WIN-SIGN-01] スクリプトが見つかりません: $rel"
    }
    $bytes = [System.IO.File]::ReadAllBytes($full)
    if ($bytes.Length -lt 3 -or $bytes[0] -ne 0xEF -or $bytes[1] -ne 0xBB -or $bytes[2] -ne 0xBF) {
        throw "[WIN-SIGN-01] UTF-8 BOM がありません (CP1252 環境での日本語誤読防止に必須): $rel"
    }
    $tokens = $null
    $errors = $null
    [System.Management.Automation.Language.Parser]::ParseFile($full, [ref]$tokens, [ref]$errors) | Out-Null
    if ($errors.Count -gt 0) {
        throw "[WIN-SIGN-01] PowerShell 5.1 構文エラー ($rel): $($errors -join '; ')"
    }
}
Write-Host "[WIN-SIGN-01] OK: 全 $($psScripts.Count) スクリプトの UTF-8 BOM と PowerShell 5.1 構文を確認"

# Windows SDK の最新 x64 signtool.exe を探索（WIN-SIGN-05/06/08 の実署名バイナリ検証に使用）
$sdkRoot = 'C:\Program Files (x86)\Windows Kits\10\bin'
$signToolCandidates = @(
    Get-ChildItem -Path $sdkRoot -Filter 'signtool.exe' -Recurse -ErrorAction SilentlyContinue |
        Where-Object { $_.FullName -like '*\x64\signtool.exe' }
)
if ($signToolCandidates.Count -eq 0) {
    throw "Windows SDK の x64 signtool.exe が見つかりません: $sdkRoot"
}
$signToolPath = (
    $signToolCandidates |
        Sort-Object -Descending -Property {
            $verDir = Split-Path -Leaf (Split-Path -Parent (Split-Path -Parent $_.FullName))
            $parsed = $null
            if ([version]::TryParse($verDir, [ref]$parsed)) { $parsed } else { [version]'0.0.0.0' }
        } |
        Select-Object -First 1
).FullName

$tempRoot = if (-not [string]::IsNullOrWhiteSpace($env:RUNNER_TEMP)) {
    $env:RUNNER_TEMP
} else {
    [System.IO.Path]::GetTempPath()
}
$sandbox = Join-Path $tempRoot ("win-sign-test-" + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $sandbox -Force | Out-Null

$signScript = Join-Path $repoRoot 'scripts\sign_windows.ps1'
$verifyScript = Join-Path $repoRoot 'scripts\verify_windows_signature.ps1'
$buildScript = Join-Path $repoRoot 'scripts\build_and_sign_windows.ps1'
$minisignScript = Join-Path $repoRoot 'scripts\sign_minisign.ps1'

try {
    # 有効な未署名 Windows PE 実行ファイルを生成（単なる MZ バイト列ではなく本物の PE ヘッダを持つ）
    $unsignedPe = Join-Path $sandbox 'unsigned_valid_pe.exe'
    Add-Type -TypeDefinition 'public class YtBrowserUnsignedPeFixture { public static void Main() {} }' -OutputAssembly $unsignedPe -OutputType ConsoleApplication
    if (-not (Test-Path -LiteralPath $unsignedPe -PathType Leaf)) {
        throw "テスト用の未署名 PE 実行ファイルを生成できませんでした: $unsignedPe"
    }

    # WIN-SIGN-02: sign_windows.ps1 サムプリント未設定拒否
    $res02 = Invoke-PsScript -ScriptPath $signScript -ScriptArgs @('-TargetFile', $unsignedPe) -EnvOverrides @{
        CODE_SIGN_CERT_THUMBPRINT = $null
        CODE_SIGN_AUDIT_DIR       = $null
        CODE_SIGN_CAPTURE_DIR     = $null
    }
    if ($res02.ExitCode -eq 0) {
        throw "[WIN-SIGN-02] sign_windows.ps1 が CODE_SIGN_CERT_THUMBPRINT 未設定で成功しました。"
    }
    if ($res02.Output -notmatch 'CODE_SIGN_CERT_THUMBPRINT') {
        throw "[WIN-SIGN-02] 想定外のエラー理由です: $($res02.Output)"
    }
    Write-Host "[WIN-SIGN-02] OK: CODE_SIGN_CERT_THUMBPRINT 未設定を拒否 (exit=$($res02.ExitCode))"

    # WIN-SIGN-03: sign_windows.ps1 サムプリント形式不正拒否
    $res03 = Invoke-PsScript -ScriptPath $signScript -ScriptArgs @('-TargetFile', $unsignedPe) -EnvOverrides @{
        CODE_SIGN_CERT_THUMBPRINT = 'INVALID-THUMBPRINT'
        CODE_SIGN_AUDIT_DIR       = $null
        CODE_SIGN_CAPTURE_DIR     = $null
    }
    if ($res03.ExitCode -eq 0) {
        throw "[WIN-SIGN-03] sign_windows.ps1 が不正サムプリントで成功しました。"
    }
    if ($res03.Output -notmatch '40') {
        throw "[WIN-SIGN-03] 想定外のエラー理由です: $($res03.Output)"
    }
    Write-Host "[WIN-SIGN-03] OK: サムプリント形式不正を拒否 (exit=$($res03.ExitCode))"

    # WIN-SIGN-04: 有効な未署名 PE に対する verify_windows_signature.ps1 の未署名拒否
    $res04 = Invoke-PsScript -ScriptPath $verifyScript -ScriptArgs @('-TargetPaths', $unsignedPe)
    if ($res04.ExitCode -eq 0) {
        throw "[WIN-SIGN-04] verify_windows_signature.ps1 が未署名 PE 実行ファイルで成功しました。"
    }
    if ($res04.Output -notmatch 'No signature found') {
        throw "[WIN-SIGN-04] 未署名による拒否（No signature found）ではなく別エラーになりました: $($res04.Output)"
    }
    Write-Host "[WIN-SIGN-04] OK: 有効な未署名 PE 実行ファイルを 'No signature found' で拒否 (exit=$($res04.ExitCode))"

    # WIN-SIGN-05: 実 SHA-256 署名済みバイナリ（signtool.exe）の正常検証
    $res05 = Invoke-PsScript -ScriptPath $verifyScript -ScriptArgs @('-TargetPaths', $signToolPath)
    if ($res05.ExitCode -ne 0) {
        throw "[WIN-SIGN-05] 実 SHA-256 署名済みバイナリの検証に失敗しました (exit=$($res05.ExitCode)): $($res05.Output)"
    }
    Write-Host "[WIN-SIGN-05] OK: 実 SHA-256 署名済みバイナリ (signtool.exe) の正常検証を通過"

    # WIN-SIGN-06: ExpectedThumbprint 不一致時の拒否
    $res06 = Invoke-PsScript -ScriptPath $verifyScript -ScriptArgs @('-TargetPaths', $signToolPath, '-ExpectedThumbprint', ('0' * 40))
    if ($res06.ExitCode -eq 0) {
        throw "[WIN-SIGN-06] ExpectedThumbprint 不一致で verify_windows_signature.ps1 が成功しました。"
    }
    if ($res06.Output -notmatch '0000000000000000000000000000000000000000') {
        throw "[WIN-SIGN-06] サムプリント不一致メッセージが確認できません: $($res06.Output)"
    }
    Write-Host "[WIN-SIGN-06] OK: ExpectedThumbprint 不一致を拒否 (exit=$($res06.ExitCode))"

    # WIN-SIGN-07: アンインストーラ署名失敗が監査ログ経由で確実に拒否されること
    $auditFailDir = Join-Path $sandbox 'audit-uninst-fail'
    $captureFailDir = Join-Path $sandbox 'capture-uninst-fail'
    New-Item -ItemType Directory -Path $auditFailDir -Force | Out-Null
    New-Item -ItemType Directory -Path $captureFailDir -Force | Out-Null

    # 本体・セットアップ相当は成功記録あり、アンインストーラ相当だけ sign_windows.ps1 が失敗する状況を再現
    $okMainId = '11111111111111111111111111111111'
    [System.IO.File]::WriteAllText((Join-Path $auditFailDir "start-$okMainId.json"), (@{ id = $okMainId; target = $signToolPath; leaf = 'signtool.exe' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditFailDir "ok-$okMainId.json"), (@{ id = $okMainId; target = $signToolPath; leaf = 'signtool.exe'; capturedPath = '' } | ConvertTo-Json), $utf8NoBom)

    $fakeUninst = Join-Path $sandbox 'uninst_temp.exe'
    Copy-Item -LiteralPath $unsignedPe -Destination $fakeUninst -Force
    $resUninstSign = Invoke-PsScript -ScriptPath $signScript -ScriptArgs @('-TargetFile', $fakeUninst) -EnvOverrides @{
        CODE_SIGN_CERT_THUMBPRINT = $null
        CODE_SIGN_AUDIT_DIR       = $auditFailDir
        CODE_SIGN_CAPTURE_DIR     = $captureFailDir
    }
    if ($resUninstSign.ExitCode -eq 0) {
        throw "[WIN-SIGN-07] アンインストーラ署名失敗の再現に失敗しました。"
    }
    $res07 = Invoke-PsScript -ScriptPath $verifyScript -ScriptArgs @('-TargetPaths', $signToolPath, '-AuditDir', $auditFailDir)
    if ($res07.ExitCode -eq 0) {
        throw "[WIN-SIGN-07] アンインストーラ署名失敗が記録されているのに verify_windows_signature.ps1 が成功しました。"
    }
    if ($res07.Output -notmatch 'uninst_temp\.exe') {
        throw "[WIN-SIGN-07] 失敗したアンインストーラ名がエラー出力に含まれません: $($res07.Output)"
    }
    Write-Host "[WIN-SIGN-07] OK: アンインストーラ署名失敗を監査ログ経由で拒否 (exit=$($res07.ExitCode))"

    # WIN-SIGN-08: 本体・ワーカー・アンインストーラの 4 点署名キャプチャ欠落拒否と、原本復元後も通過すること
    $okPlayerOnlyId = '11111111111111111111111111111113'
    $auditMissingUninstDir = Join-Path $sandbox 'audit-missing-uninst-cap'
    New-Item -ItemType Directory -Path $auditMissingUninstDir -Force | Out-Null
    [System.IO.File]::WriteAllText((Join-Path $auditMissingUninstDir "start-$okMainId.json"), (@{ id = $okMainId; target = $signToolPath; leaf = 'yt-browser.exe' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditMissingUninstDir "ok-$okMainId.json"), (@{ id = $okMainId; target = $signToolPath; leaf = 'yt-browser.exe'; captureKind = 'app'; capturedPath = $signToolPath } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditMissingUninstDir "start-$okPlayerOnlyId.json"), (@{ id = $okPlayerOnlyId; target = $signToolPath; leaf = 'ytb-player.exe' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditMissingUninstDir "ok-$okPlayerOnlyId.json"), (@{ id = $okPlayerOnlyId; target = $signToolPath; leaf = 'ytb-player.exe'; captureKind = 'player'; capturedPath = $signToolPath } | ConvertTo-Json), $utf8NoBom)

    $res08a = Invoke-PsScript -ScriptPath $verifyScript -ScriptArgs @('-TargetPaths', $signToolPath, '-AuditDir', $auditMissingUninstDir)
    if ($res08a.ExitCode -eq 0) {
        throw "[WIN-SIGN-08] アンインストーラ署名キャプチャ欠落なのに verify_windows_signature.ps1 が成功しました。"
    }
    if ($res08a.Output -notmatch 'uninstfinalize') {
        throw "[WIN-SIGN-08] アンインストーラ欠落エラーの理由が想定外です: $($res08a.Output)"
    }

    $auditMissingAppDir = Join-Path $sandbox 'audit-missing-app-cap'
    New-Item -ItemType Directory -Path $auditMissingAppDir -Force | Out-Null
    $okUninstOnlyId = '11111111111111111111111111111112'
    [System.IO.File]::WriteAllText((Join-Path $auditMissingAppDir "start-$okMainId.json"), (@{ id = $okMainId; target = $signToolPath; leaf = 'signtool.exe' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditMissingAppDir "ok-$okMainId.json"), (@{ id = $okMainId; target = $signToolPath; leaf = 'signtool.exe'; captureKind = 'setup'; capturedPath = '' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditMissingAppDir "start-$okPlayerOnlyId.json"), (@{ id = $okPlayerOnlyId; target = $signToolPath; leaf = 'ytb-player.exe' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditMissingAppDir "ok-$okPlayerOnlyId.json"), (@{ id = $okPlayerOnlyId; target = $signToolPath; leaf = 'ytb-player.exe'; captureKind = 'player'; capturedPath = $signToolPath } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditMissingAppDir "start-$okUninstOnlyId.json"), (@{ id = $okUninstOnlyId; target = $signToolPath; leaf = 'nst1234.tmp' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditMissingAppDir "ok-$okUninstOnlyId.json"), (@{ id = $okUninstOnlyId; target = $signToolPath; leaf = 'nst1234.tmp'; captureKind = 'uninstaller'; capturedPath = $signToolPath } | ConvertTo-Json), $utf8NoBom)

    $res08a2 = Invoke-PsScript -ScriptPath $verifyScript -ScriptArgs @('-TargetPaths', $signToolPath, '-AuditDir', $auditMissingAppDir)
    if ($res08a2.ExitCode -eq 0) {
        throw "[WIN-SIGN-08] アプリ本体署名キャプチャ欠落なのに verify_windows_signature.ps1 が成功しました。"
    }
    if ($res08a2.Output -notmatch 'yt-browser\.exe') {
        throw "[WIN-SIGN-08] アプリ本体欠落エラーの理由が想定外です: $($res08a2.Output)"
    }

    $auditMissingPlayerDir = Join-Path $sandbox 'audit-missing-player-cap'
    New-Item -ItemType Directory -Path $auditMissingPlayerDir -Force | Out-Null
    [System.IO.File]::WriteAllText((Join-Path $auditMissingPlayerDir "start-$okMainId.json"), (@{ id = $okMainId; target = $signToolPath; leaf = 'yt-browser.exe' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditMissingPlayerDir "ok-$okMainId.json"), (@{ id = $okMainId; target = $signToolPath; leaf = 'yt-browser.exe'; captureKind = 'app'; capturedPath = $signToolPath } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditMissingPlayerDir "start-$okUninstOnlyId.json"), (@{ id = $okUninstOnlyId; target = $signToolPath; leaf = 'nst1234.tmp' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditMissingPlayerDir "ok-$okUninstOnlyId.json"), (@{ id = $okUninstOnlyId; target = $signToolPath; leaf = 'nst1234.tmp'; captureKind = 'uninstaller'; capturedPath = $signToolPath } | ConvertTo-Json), $utf8NoBom)

    $res08a3 = Invoke-PsScript -ScriptPath $verifyScript -ScriptArgs @('-TargetPaths', $signToolPath, '-AuditDir', $auditMissingPlayerDir)
    if ($res08a3.ExitCode -eq 0) {
        throw "[WIN-SIGN-08] メディアワーカー署名キャプチャ欠落なのに verify_windows_signature.ps1 が成功しました。"
    }
    if ($res08a3.Output -notmatch 'ytb-player\.exe') {
        throw "[WIN-SIGN-08] メディアワーカー欠落エラーの理由が想定外です: $($res08a3.Output)"
    }

    $auditValidCapDir = Join-Path $sandbox 'audit-valid-cap'
    $captureValidDir = Join-Path $sandbox 'capture-valid-cap'
    New-Item -ItemType Directory -Path $auditValidCapDir -Force | Out-Null
    New-Item -ItemType Directory -Path $captureValidDir -Force | Out-Null

    # sign_windows.ps1 の実際の監査・4 点捕捉経路（本体・ワーカー・DLL 非捕捉・一時アンインストーラ・セットアップ）を通す
    # モックは全 12 引数（サムプリント・タイムスタンプ URL・対象ファイルパス・余剰引数なし）を厳密照合し、
    # 一致したときのみ未署名ファイルを署名済みフィクスチャへ置換することで「署名後に捕捉していること」まで検証する
    $mockSignTool = Join-Path $sandbox 'mock_signtool.cmd'
    $mockCmdLines = @(
        '@echo off',
        'if /I not "%~1"=="sign" exit /b 91',
        'if /I not "%~2"=="/s" exit /b 92',
        'if /I not "%~3"=="My" exit /b 93',
        'if /I not "%~4"=="/sha1" exit /b 94',
        'if /I not "%~5"=="%MOCK_EXPECT_THUMBPRINT%" exit /b 95',
        'if /I not "%~6"=="/fd" exit /b 96',
        'if /I not "%~7"=="SHA256" exit /b 97',
        'if /I not "%~8"=="/tr" exit /b 98',
        'if not "%~9"=="%MOCK_EXPECT_TIMESTAMP_URL%" exit /b 99',
        'shift',
        'shift',
        'shift',
        'shift',
        'shift',
        'shift',
        'shift',
        'shift',
        'shift',
        'if /I not "%~1"=="/td" exit /b 100',
        'if /I not "%~2"=="SHA256" exit /b 101',
        'if /I not "%~3"=="%MOCK_EXPECT_TARGET%" exit /b 102',
        'if not "%~4"=="" exit /b 103',
        'copy /Y "%MOCK_SIGNED_FIXTURE%" "%~3" >nul',
        'if errorlevel 1 exit /b 104',
        'exit /b 0'
    )
    [System.IO.File]::WriteAllText($mockSignTool, (($mockCmdLines -join "`r`n") + "`r`n"), [System.Text.Encoding]::ASCII)

    $simApp = Join-Path $sandbox 'yt-browser.exe'
    $simPlayer = Join-Path $sandbox 'ytb-player.exe'
    $simDll = Join-Path $sandbox 'helper_plugin.dll'
    $simUninst = Join-Path $sandbox 'nsu1234.exe'
    $simSetup = Join-Path $sandbox 'yt-browser_0.15.1_x64-setup.exe'
    # 初期状態は未署名 PE とし、sign_windows.ps1 が正しい引数で署名コマンドを呼んだ後のみ署名済みになることを担保する
    Copy-Item -LiteralPath $unsignedPe -Destination $simApp -Force
    Copy-Item -LiteralPath $unsignedPe -Destination $simPlayer -Force
    Copy-Item -LiteralPath $unsignedPe -Destination $simDll -Force
    Copy-Item -LiteralPath $unsignedPe -Destination $simUninst -Force
    Copy-Item -LiteralPath $unsignedPe -Destination $simSetup -Force

    $expectedThumb = 'A' * 40
    $expectedTsUrl = 'http://timestamp.example.invalid/rfc3161'
    foreach ($simTarget in @($simApp, $simPlayer, $simDll, $simUninst, $simSetup)) {
        $resolvedSimTarget = (Resolve-Path -LiteralPath $simTarget).ProviderPath
        $signEnv = @{
            CODE_SIGN_CERT_THUMBPRINT  = $expectedThumb
            CODE_SIGN_TIMESTAMP_URL    = $expectedTsUrl
            CODE_SIGN_AUDIT_DIR        = $auditValidCapDir
            CODE_SIGN_CAPTURE_DIR      = $captureValidDir
            MOCK_EXPECT_THUMBPRINT     = $expectedThumb
            MOCK_EXPECT_TIMESTAMP_URL  = $expectedTsUrl
            MOCK_EXPECT_TARGET         = $resolvedSimTarget
            MOCK_SIGNED_FIXTURE        = $signToolPath
        }
        $rSign = Invoke-PsScript -ScriptPath $signScript -ScriptArgs @('-TargetFile', $simTarget, '-SignToolPath', $mockSignTool) -EnvOverrides $signEnv
        if ($rSign.ExitCode -ne 0) {
            throw "[WIN-SIGN-08] sign_windows.ps1 の捕捉経路テストに失敗しました ($simTarget, exit=$($rSign.ExitCode)): $($rSign.Output)"
        }
    }
    # ytb-player.exe が 'uninstaller' へ誤分類されず 'player' として記録され、setup が 'setup' として記録されていることを直接検証する
    $okRecords08 = @(Get-ChildItem -LiteralPath $auditValidCapDir -Filter 'ok-*.json' -File | ForEach-Object {
        [System.IO.File]::ReadAllText($_.FullName, $utf8NoBom) | ConvertFrom-Json
    })
    $kindByLeaf = @{}
    foreach ($rec in $okRecords08) {
        $kindByLeaf[$rec.leaf] = $rec.captureKind
    }
    if ($kindByLeaf['yt-browser.exe'] -ne 'app' -or $kindByLeaf['ytb-player.exe'] -ne 'player' -or $kindByLeaf['nsu1234.exe'] -ne 'uninstaller' -or $kindByLeaf['yt-browser_0.15.1_x64-setup.exe'] -ne 'setup' -or -not [string]::IsNullOrEmpty($kindByLeaf['helper_plugin.dll'])) {
        throw "[WIN-SIGN-08] sign_windows.ps1 の 4 分類 captureKind が期待と一致しません: $($kindByLeaf | ConvertTo-Json -Compress)"
    }

    # NSIS が !uninstfinalize 直後に一時アンインストーラを削除する挙動と、
    # ビルド後にアプリ本体・ワーカーが未署名原本へ置換されても捕捉済みコピーで検証できる挙動を再現する
    Remove-Item -LiteralPath $simUninst -Force
    Copy-Item -LiteralPath $unsignedPe -Destination $simApp -Force
    Copy-Item -LiteralPath $unsignedPe -Destination $simPlayer -Force

    $capturedFiles = @(Get-ChildItem -LiteralPath $captureValidDir -File -ErrorAction SilentlyContinue | Sort-Object Name)
    $hasAppCapture = @($capturedFiles | Where-Object { $_.Name -like '*-yt-browser.exe' }).Count -eq 1
    $hasPlayerCapture = @($capturedFiles | Where-Object { $_.Name -like '*-ytb-player.exe' }).Count -eq 1
    $hasUninstCapture = @($capturedFiles | Where-Object { $_.Name -like '*-nsu1234.exe' }).Count -eq 1
    if ($capturedFiles.Count -ne 3 -or (-not $hasAppCapture) -or (-not $hasPlayerCapture) -or (-not $hasUninstCapture)) {
        $names = ($capturedFiles | ForEach-Object { $_.Name }) -join ', '
        throw "[WIN-SIGN-08] 本体・ワーカー・一時アンインストーラの 3 件が捕捉されるべきですが実測は ($($capturedFiles.Count) 件: $names) です。"
    }

    # build_and_sign_windows.ps1 と同様にセットアップのみ -TargetPaths へ渡し、本体・ワーカー・アンインストーラは監査キャプチャ経由で 4 点検証する
    $verify08Output = (& $verifyScript -TargetPaths @($simSetup) -AuditDir $auditValidCapDir *>&1 | ForEach-Object { $_.ToString() }) -join [Environment]::NewLine
    if ($LASTEXITCODE -ne 0) {
        throw "[WIN-SIGN-08] sign_windows.ps1 生成の監査ログ・捕捉バイナリ 4 点検証が失敗しました: $verify08Output"
    }
    foreach ($expectedName in @('yt-browser\.exe', 'ytb-player\.exe', 'nsu1234\.exe', 'yt-browser_0\.15\.1_x64-setup\.exe')) {
        if ($verify08Output -notmatch "検証成功:.*$expectedName") {
            throw "[WIN-SIGN-08] 検証成功出力に '$expectedName' が確認できません: $verify08Output"
        }
    }
    $okUninstId = '22222222222222222222222222222222'
    $okAppId = '33333333333333333333333333333333'
    $okPlayerId = '44444444444444444444444444444444'

    $auditUnsignedCapDir = Join-Path $sandbox 'audit-unsigned-cap'
    New-Item -ItemType Directory -Path $auditUnsignedCapDir -Force | Out-Null
    [System.IO.File]::WriteAllText((Join-Path $auditUnsignedCapDir "start-$okAppId.json"), (@{ id = $okAppId; target = $signToolPath; leaf = 'yt-browser.exe' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditUnsignedCapDir "ok-$okAppId.json"), (@{ id = $okAppId; target = $signToolPath; leaf = 'yt-browser.exe'; captureKind = 'app'; capturedPath = $signToolPath } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditUnsignedCapDir "start-$okPlayerId.json"), (@{ id = $okPlayerId; target = $signToolPath; leaf = 'ytb-player.exe' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditUnsignedCapDir "ok-$okPlayerId.json"), (@{ id = $okPlayerId; target = $signToolPath; leaf = 'ytb-player.exe'; captureKind = 'player'; capturedPath = $signToolPath } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditUnsignedCapDir "start-$okUninstId.json"), (@{ id = $okUninstId; target = $unsignedPe; leaf = 'unsigned_valid_pe.exe' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditUnsignedCapDir "ok-$okUninstId.json"), (@{ id = $okUninstId; target = $unsignedPe; leaf = 'unsigned_valid_pe.exe'; captureKind = 'uninstaller'; capturedPath = $unsignedPe } | ConvertTo-Json), $utf8NoBom)
    $res08c = Invoke-PsScript -ScriptPath $verifyScript -ScriptArgs @('-TargetPaths', $signToolPath, '-AuditDir', $auditUnsignedCapDir)
    if ($res08c.ExitCode -eq 0) {
        throw "[WIN-SIGN-08] 未署名のキャプチャ済みアンインストーラで verify_windows_signature.ps1 が成功しました。"
    }
    if ($res08c.Output -notmatch 'No signature found') {
        throw "[WIN-SIGN-08] 未署名アンインストーラキャプチャの拒否理由が想定外です: $($res08c.Output)"
    }

    $auditUnsignedAppCapDir = Join-Path $sandbox 'audit-unsigned-app-cap'
    New-Item -ItemType Directory -Path $auditUnsignedAppCapDir -Force | Out-Null
    [System.IO.File]::WriteAllText((Join-Path $auditUnsignedAppCapDir "start-$okAppId.json"), (@{ id = $okAppId; target = $unsignedPe; leaf = 'yt-browser.exe' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditUnsignedAppCapDir "ok-$okAppId.json"), (@{ id = $okAppId; target = $unsignedPe; leaf = 'yt-browser.exe'; captureKind = 'app'; capturedPath = $unsignedPe } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditUnsignedAppCapDir "start-$okPlayerId.json"), (@{ id = $okPlayerId; target = $signToolPath; leaf = 'ytb-player.exe' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditUnsignedAppCapDir "ok-$okPlayerId.json"), (@{ id = $okPlayerId; target = $signToolPath; leaf = 'ytb-player.exe'; captureKind = 'player'; capturedPath = $signToolPath } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditUnsignedAppCapDir "start-$okUninstId.json"), (@{ id = $okUninstId; target = $signToolPath; leaf = 'nst1234.tmp' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditUnsignedAppCapDir "ok-$okUninstId.json"), (@{ id = $okUninstId; target = $signToolPath; leaf = 'nst1234.tmp'; captureKind = 'uninstaller'; capturedPath = $signToolPath } | ConvertTo-Json), $utf8NoBom)
    $res08d = Invoke-PsScript -ScriptPath $verifyScript -ScriptArgs @('-TargetPaths', $signToolPath, '-AuditDir', $auditUnsignedAppCapDir)
    if ($res08d.ExitCode -eq 0) {
        throw "[WIN-SIGN-08] 未署名のキャプチャ済みアプリ本体で verify_windows_signature.ps1 が成功しました。"
    }
    if ($res08d.Output -notmatch 'No signature found') {
        throw "[WIN-SIGN-08] 未署名アプリ本体キャプチャの拒否理由が想定外です: $($res08d.Output)"
    }

    $auditUnsignedPlayerCapDir = Join-Path $sandbox 'audit-unsigned-player-cap'
    New-Item -ItemType Directory -Path $auditUnsignedPlayerCapDir -Force | Out-Null
    [System.IO.File]::WriteAllText((Join-Path $auditUnsignedPlayerCapDir "start-$okAppId.json"), (@{ id = $okAppId; target = $signToolPath; leaf = 'yt-browser.exe' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditUnsignedPlayerCapDir "ok-$okAppId.json"), (@{ id = $okAppId; target = $signToolPath; leaf = 'yt-browser.exe'; captureKind = 'app'; capturedPath = $signToolPath } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditUnsignedPlayerCapDir "start-$okPlayerId.json"), (@{ id = $okPlayerId; target = $unsignedPe; leaf = 'ytb-player.exe' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditUnsignedPlayerCapDir "ok-$okPlayerId.json"), (@{ id = $okPlayerId; target = $unsignedPe; leaf = 'ytb-player.exe'; captureKind = 'player'; capturedPath = $unsignedPe } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditUnsignedPlayerCapDir "start-$okUninstId.json"), (@{ id = $okUninstId; target = $signToolPath; leaf = 'nst1234.tmp' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditUnsignedPlayerCapDir "ok-$okUninstId.json"), (@{ id = $okUninstId; target = $signToolPath; leaf = 'nst1234.tmp'; captureKind = 'uninstaller'; capturedPath = $signToolPath } | ConvertTo-Json), $utf8NoBom)
    $res08e = Invoke-PsScript -ScriptPath $verifyScript -ScriptArgs @('-TargetPaths', $signToolPath, '-AuditDir', $auditUnsignedPlayerCapDir)
    if ($res08e.ExitCode -eq 0) {
        throw "[WIN-SIGN-08] 未署名のキャプチャ済みメディアワーカーで verify_windows_signature.ps1 が成功しました。"
    }
    if ($res08e.Output -notmatch 'No signature found') {
        throw "[WIN-SIGN-08] 未署名メディアワーカーキャプチャの拒否理由が想定外です: $($res08e.Output)"
    }

    # FFmpeg 共有 DLL（av*.dll / sw*.dll）が監査ログに記録されている場合は LGPLv3 非署名不変条件違反として拒否する
    $auditSignedFfmpegDllDir = Join-Path $sandbox 'audit-signed-ffmpeg-dll'
    New-Item -ItemType Directory -Path $auditSignedFfmpegDllDir -Force | Out-Null
    $okFfmpegDllId = '55555555555555555555555555555555'
    [System.IO.File]::WriteAllText((Join-Path $auditSignedFfmpegDllDir "start-$okAppId.json"), (@{ id = $okAppId; target = $signToolPath; leaf = 'yt-browser.exe' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditSignedFfmpegDllDir "ok-$okAppId.json"), (@{ id = $okAppId; target = $signToolPath; leaf = 'yt-browser.exe'; captureKind = 'app'; capturedPath = $signToolPath } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditSignedFfmpegDllDir "start-$okPlayerId.json"), (@{ id = $okPlayerId; target = $signToolPath; leaf = 'ytb-player.exe' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditSignedFfmpegDllDir "ok-$okPlayerId.json"), (@{ id = $okPlayerId; target = $signToolPath; leaf = 'ytb-player.exe'; captureKind = 'player'; capturedPath = $signToolPath } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditSignedFfmpegDllDir "start-$okUninstId.json"), (@{ id = $okUninstId; target = $signToolPath; leaf = 'nst1234.tmp' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditSignedFfmpegDllDir "ok-$okUninstId.json"), (@{ id = $okUninstId; target = $signToolPath; leaf = 'nst1234.tmp'; captureKind = 'uninstaller'; capturedPath = $signToolPath } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditSignedFfmpegDllDir "start-$okFfmpegDllId.json"), (@{ id = $okFfmpegDllId; target = $signToolPath; leaf = 'avcodec-63.dll' } | ConvertTo-Json), $utf8NoBom)
    [System.IO.File]::WriteAllText((Join-Path $auditSignedFfmpegDllDir "ok-$okFfmpegDllId.json"), (@{ id = $okFfmpegDllId; target = $signToolPath; leaf = 'avcodec-63.dll'; captureKind = ''; capturedPath = '' } | ConvertTo-Json), $utf8NoBom)
    $res08f = Invoke-PsScript -ScriptPath $verifyScript -ScriptArgs @('-TargetPaths', $signToolPath, '-AuditDir', $auditSignedFfmpegDllDir)
    if ($res08f.ExitCode -eq 0) {
        throw "[WIN-SIGN-08] 監査ログに FFmpeg 共有 DLL (avcodec-63.dll) の署名記録があるのに verify_windows_signature.ps1 が成功しました。"
    }
    if ($res08f.Output -notmatch 'avcodec-63\.dll') {
        throw "[WIN-SIGN-08] FFmpeg 共有 DLL 署名記録の拒否理由が想定外です: $($res08f.Output)"
    }
    Write-Host "[WIN-SIGN-08] OK: 4 点監査の欠落拒否、未署名キャプチャ拒否、FFmpeg DLL 署名記録拒否、4 分類捕捉・検証通過を確認"

    # WIN-SIGN-09: 複数証明書 PFX・秘密鍵なし PFX が Import-PfxCertificate 呼び出し前に拒否され、
    # かつ有効な秘密鍵付き単一証明書 PFX のみが EphemeralKeySet 事前検証を通過してスパイへ到達すること
    $rootCerts = @(Get-ChildItem -Path 'Cert:\LocalMachine\Root' | Select-Object -First 2)
    if ($rootCerts.Count -lt 2) {
        throw "[WIN-SIGN-09] テスト用の公開ルート証明書を 2 件取得できませんでした。"
    }
    $multiCol = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2Collection
    $multiThumbs = @()
    foreach ($rc in $rootCerts) {
        [void]$multiCol.Add($rc)
        $multiThumbs += $rc.Thumbprint.ToUpperInvariant()
    }
    $multiPfxBytes = $multiCol.Export([System.Security.Cryptography.X509Certificates.X509ContentType]::Pkcs12, 'ci-multi-cert-test')
    $multiPfxB64 = [Convert]::ToBase64String($multiPfxBytes)

    $singleNoKeyCol = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2Collection
    [void]$singleNoKeyCol.Add($rootCerts[0])
    $singleNoKeyPfxBytes = $singleNoKeyCol.Export([System.Security.Cryptography.X509Certificates.X509ContentType]::Pkcs12, 'ci-nokey-cert-test')
    $singleNoKeyPfxB64 = [Convert]::ToBase64String($singleNoKeyPfxBytes)

    $rsaTest = [System.Security.Cryptography.RSA]::Create(2048)
    $tempTrustCer = Join-Path $sandbox 'temp_trust_root.cer'
    $tempTrustThumb = ''
    try {
        $certReq = New-Object System.Security.Cryptography.X509Certificates.CertificateRequest(
            'CN=yt-browser-ci-ephemeral-test',
            $rsaTest,
            [System.Security.Cryptography.HashAlgorithmName]::SHA256,
            [System.Security.Cryptography.RSASignaturePadding]::Pkcs1
        )
        $selfSigned = $certReq.CreateSelfSigned([DateTimeOffset]::UtcNow.AddMinutes(-5), [DateTimeOffset]::UtcNow.AddHours(1))
        try {
            $validKeyPfxBytes = $selfSigned.Export([System.Security.Cryptography.X509Certificates.X509ContentType]::Pkcs12, 'ci-valid-key-test')
            $publicCerBytes = $selfSigned.Export([System.Security.Cryptography.X509Certificates.X509ContentType]::Cert)
            [System.IO.File]::WriteAllBytes($tempTrustCer, $publicCerBytes)
            $tempTrustThumb = $selfSigned.Thumbprint.ToUpperInvariant()
        } finally {
            $selfSigned.Dispose()
        }
    } finally {
        $rsaTest.Dispose()
    }
    $validKeyPfxB64 = [Convert]::ToBase64String($validKeyPfxBytes)

    $isolatedRunnerTemp = Join-Path $sandbox 'runner-temp'
    New-Item -ItemType Directory -Path $isolatedRunnerTemp -Force | Out-Null

    # Import-PfxCertificate を同名関数でシャドウし、事前検証突破時にのみ発火するスパイラッパーを用意する
    $spyWrapper = Join-Path $sandbox 'win_sign_09_import_spy.ps1'
    $spyCode = @'
param(
    [Parameter(Mandatory = $true)]
    [string]$TargetScript,
    [Parameter(Mandatory = $true)]
    [string]$MarkerPath,
    [switch]$DryRun,
    [string]$MinisignPath = ''
)
function global:Import-PfxCertificate {
    [System.IO.File]::WriteAllText($MarkerPath, 'CALLED', [System.Text.UTF8Encoding]::new($false))
    throw 'UNEXPECTED_IMPORT_PFX_CERTIFICATE_CALLED'
}
if ($DryRun) {
    $callArgs = @{ DryRun = $true }
    if (-not [string]::IsNullOrWhiteSpace($MinisignPath)) {
        $callArgs['MinisignPath'] = $MinisignPath
    }
    & $TargetScript @callArgs
} else {
    & $TargetScript
}
'@
    [System.IO.File]::WriteAllText($spyWrapper, $spyCode, [System.Text.UTF8Encoding]::new($true))

    # 9a: 複数証明書 PFX は Import-PfxCertificate 呼び出し前に拒否される
    $marker09a = Join-Path $sandbox 'import-called-09a.txt'
    $ghEnv09a = Join-Path $sandbox 'github-env-09a.txt'
    $res09a = Invoke-PsScript -ScriptPath $spyWrapper -ScriptArgs @('-TargetScript', $buildScript, '-MarkerPath', $marker09a) -EnvOverrides @{
        CODE_SIGN_PFX_BASE64      = $multiPfxB64
        CODE_SIGN_PFX_PASSWORD    = 'ci-multi-cert-test'
        TAURI_SIGNING_PRIVATE_KEY = 'dummy-tauri-key-for-pfx-precheck'
        RUNNER_TEMP               = $isolatedRunnerTemp
        GITHUB_ENV                = $ghEnv09a
    }
    if ($res09a.ExitCode -eq 0) {
        throw "[WIN-SIGN-09] 複数証明書 PFX で build_and_sign_windows.ps1 が成功しました。"
    }
    if ((Test-Path -LiteralPath $marker09a) -or ($res09a.Output -match 'UNEXPECTED_IMPORT_PFX_CERTIFICATE_CALLED')) {
        throw "[WIN-SIGN-09] 複数証明書 PFX の事前検証をすり抜けて Import-PfxCertificate が呼ばれました: $($res09a.Output)"
    }
    if ($res09a.Output -notmatch '\(2\s') {
        throw "[WIN-SIGN-09] 複数証明書拒否エラー (2 件) が確認できません: $($res09a.Output)"
    }
    if ((Test-Path -LiteralPath $ghEnv09a) -and ((Get-Item -LiteralPath $ghEnv09a).Length -gt 0)) {
        throw "[WIN-SIGN-09] インポート前拒否なのに GITHUB_ENV へ書き込みが発生しました。"
    }
    foreach ($tp in $multiThumbs) {
        if (Test-Path -LiteralPath "Cert:\CurrentUser\My\$tp") {
            throw "[WIN-SIGN-09] 拒否した複数証明書 PFX の証明書が Cert:\CurrentUser\My に残存しています: $tp"
        }
    }
    $leftoverDirs = @(Get-ChildItem -LiteralPath $isolatedRunnerTemp -Filter 'codesign-*' -Directory -ErrorAction SilentlyContinue)
    if ($leftoverDirs.Count -gt 0) {
        throw "[WIN-SIGN-09] 一時ディレクトリ codesign-* が残存しています。"
    }

    # 9b: 秘密鍵を含まない単一証明書 PFX も Import-PfxCertificate 呼び出し前に拒否される
    $marker09b = Join-Path $sandbox 'import-called-09b.txt'
    $ghEnv09b = Join-Path $sandbox 'github-env-09b.txt'
    $res09b = Invoke-PsScript -ScriptPath $spyWrapper -ScriptArgs @('-TargetScript', $buildScript, '-MarkerPath', $marker09b) -EnvOverrides @{
        CODE_SIGN_PFX_BASE64      = $singleNoKeyPfxB64
        CODE_SIGN_PFX_PASSWORD    = 'ci-nokey-cert-test'
        TAURI_SIGNING_PRIVATE_KEY = 'dummy-tauri-key-for-pfx-precheck'
        RUNNER_TEMP               = $isolatedRunnerTemp
        GITHUB_ENV                = $ghEnv09b
    }
    if ($res09b.ExitCode -eq 0) {
        throw "[WIN-SIGN-09] 秘密鍵なし単一証明書 PFX で build_and_sign_windows.ps1 が成功しました。"
    }
    if ((Test-Path -LiteralPath $marker09b) -or ($res09b.Output -match 'UNEXPECTED_IMPORT_PFX_CERTIFICATE_CALLED')) {
        throw "[WIN-SIGN-09] 秘密鍵なし PFX の事前検証をすり抜けて Import-PfxCertificate が呼ばれました: $($res09b.Output)"
    }
    if ($res09b.Output -notmatch 'HasPrivateKey=False') {
        throw "[WIN-SIGN-09] 秘密鍵なし PFX 拒否エラー (HasPrivateKey=False) が確認できません: $($res09b.Output)"
    }
    if ((Test-Path -LiteralPath $ghEnv09b) -and ((Get-Item -LiteralPath $ghEnv09b).Length -gt 0)) {
        throw "[WIN-SIGN-09] 秘密鍵なし PFX 拒否なのに GITHUB_ENV へ書き込みが発生しました。"
    }
    $leftoverDirs = @(Get-ChildItem -LiteralPath $isolatedRunnerTemp -Filter 'codesign-*' -Directory -ErrorAction SilentlyContinue)
    if ($leftoverDirs.Count -gt 0) {
        throw "[WIN-SIGN-09] 秘密鍵なし PFX 拒否後に一時ディレクトリ codesign-* が残存しています。"
    }

    # 9c: 陽性対照として実 RSA 秘密鍵付き単一証明書 PFX は EphemeralKeySet 検証を通過し、
    # スパイが Import-PfxCertificate 呼び出しを確実に捕捉することと finally の一時領域掃討を確認する
    $marker09c = Join-Path $sandbox 'import-called-09c.txt'
    $ghEnv09c = Join-Path $sandbox 'github-env-09c.txt'
    $res09c = Invoke-PsScript -ScriptPath $spyWrapper -ScriptArgs @('-TargetScript', $buildScript, '-MarkerPath', $marker09c) -EnvOverrides @{
        CODE_SIGN_PFX_BASE64      = $validKeyPfxB64
        CODE_SIGN_PFX_PASSWORD    = 'ci-valid-key-test'
        TAURI_SIGNING_PRIVATE_KEY = 'dummy-tauri-key-for-pfx-precheck'
        RUNNER_TEMP               = $isolatedRunnerTemp
        GITHUB_ENV                = $ghEnv09c
    }
    if ($res09c.ExitCode -eq 0) {
        throw "[WIN-SIGN-09] スパイ制御下の有効 PFX テストが想定外に成功しました。"
    }
    if (-not (Test-Path -LiteralPath $marker09c) -or ($res09c.Output -notmatch 'UNEXPECTED_IMPORT_PFX_CERTIFICATE_CALLED')) {
        throw "[WIN-SIGN-09] 実 RSA 秘密鍵付き単一証明書 PFX が EphemeralKeySet 検証通過後にスパイへ到達しませんでした: $($res09c.Output)"
    }
    $leftoverDirs = @(Get-ChildItem -LiteralPath $isolatedRunnerTemp -Filter 'codesign-*' -Directory -ErrorAction SilentlyContinue)
    if ($leftoverDirs.Count -gt 0) {
        throw "[WIN-SIGN-09] Import-PfxCertificate 例外後に一時ディレクトリ codesign-* が残存しています。"
    }
    Write-Host "[WIN-SIGN-09] OK: 複数証明書・秘密鍵なし PFX のインポート前直接拒否と有効秘密鍵 PFX の EphemeralKeySet 通過を確認"

    # WIN-SIGN-10: cleanup_windows_signing.ps1 が残存 codesign-* / minisign-* と一時秘密ファイルを掃討すること
    $leftoverMsDir = Join-Path $isolatedRunnerTemp 'minisign-leftover-test'
    New-Item -ItemType Directory -Path $leftoverMsDir -Force | Out-Null
    [System.IO.File]::WriteAllBytes((Join-Path $leftoverMsDir 'signing.key'), [byte[]]@(5, 6, 7, 8))
    [System.IO.File]::WriteAllBytes((Join-Path $leftoverMsDir 'stdin.in'), [byte[]]@(9, 10))
    $cleanupScript = Join-Path $repoRoot 'scripts\cleanup_windows_signing.ps1'
    $leftoverDir = Join-Path $isolatedRunnerTemp 'codesign-leftover-test'
    New-Item -ItemType Directory -Path $leftoverDir -Force | Out-Null
    [System.IO.File]::WriteAllBytes((Join-Path $leftoverDir 'codesign.pfx'), [byte[]]@(1, 2, 3, 4))
    $res10 = Invoke-PsScript -ScriptPath $cleanupScript -EnvOverrides @{
        RUNNER_TEMP                   = $isolatedRunnerTemp
        CODE_SIGN_CLEANUP_THUMBPRINTS = $null
        CODE_SIGN_CLEANUP_THUMBPRINT  = $null
    }
    if ($res10.ExitCode -ne 0) {
        throw "[WIN-SIGN-10] cleanup_windows_signing.ps1 が失敗しました (exit=$($res10.ExitCode)): $($res10.Output)"
    }
    if ((Test-Path -LiteralPath $leftoverDir) -or (Test-Path -LiteralPath $leftoverMsDir)) {
        throw "[WIN-SIGN-10] cleanup_windows_signing.ps1 が codesign-leftover-test を削除できませんでした。"
    }
    Write-Host "[WIN-SIGN-10] OK: cleanup_windows_signing.ps1 の残存一時ディレクトリ掃討を確認"

    # WIN-SIGN-11: -TrustCertPath が検証失敗時でも元エラーを保ったまま一時ルート証明書を削除すること
    $currentPrincipal = New-Object Security.Principal.WindowsPrincipal([Security.Principal.WindowsIdentity]::GetCurrent())
    $isAdmin = $currentPrincipal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
    $rootCheckPath = "Cert:\LocalMachine\Root\$tempTrustThumb"
    if ($isAdmin) {
        if (Test-Path -LiteralPath $rootCheckPath) {
            throw "[WIN-SIGN-11] テスト用一時証明書が実行前から Cert:\LocalMachine\Root に存在します: $tempTrustThumb"
        }
        try {
            $res11 = Invoke-PsScript -ScriptPath $verifyScript -ScriptArgs @('-TargetPaths', $unsignedPe, '-TrustCertPath', $tempTrustCer)
            if ($res11.ExitCode -eq 0) {
                throw "[WIN-SIGN-11] 未署名 PE に対する -TrustCertPath 検証が想定外に成功しました。"
            }
            if ($res11.Output -notmatch [regex]::Escape($tempTrustThumb)) {
                throw "[WIN-SIGN-11] 一時ルート証明書の登録・削除ログにサムプリント ($tempTrustThumb) が確認できません: $($res11.Output)"
            }
            if ($res11.Output -notmatch 'No signature found') {
                throw "[WIN-SIGN-11] 元の署名検証エラー (No signature found) が保持されていません: $($res11.Output)"
            }
            if (Test-Path -LiteralPath $rootCheckPath) {
                throw "[WIN-SIGN-11] 検証失敗後に一時ルート証明書が Cert:\LocalMachine\Root に残存しています: $tempTrustThumb"
            }
        } finally {
            if (Test-Path -LiteralPath $rootCheckPath) {
                Remove-Item -LiteralPath $rootCheckPath -Force -ErrorAction SilentlyContinue
            }
        }
        Write-Host "[WIN-SIGN-11] OK: -TrustCertPath の検証失敗時ロールバックと元エラー保持を確認 ($tempTrustThumb)"
    } elseif ($env:GITHUB_ACTIONS -eq 'true') {
        throw "[WIN-SIGN-11] GitHub Actions ランナーで管理者権限がなく -TrustCertPath ロールバック検証を実行できません。"
    } else {
        $res11NonAdmin = Invoke-PsScript -ScriptPath $verifyScript -ScriptArgs @('-TargetPaths', $unsignedPe, '-TrustCertPath', $tempTrustCer)
        if ($res11NonAdmin.ExitCode -eq 0) {
            throw "[WIN-SIGN-11] 非管理者環境で -TrustCertPath が想定外に成功しました。"
        }
        if ($res11NonAdmin.Output -notmatch '-TrustCertPath') {
            throw "[WIN-SIGN-11] 非管理者拒否メッセージに -TrustCertPath が含まれません: $($res11NonAdmin.Output)"
        }
        Write-Host "[WIN-SIGN-11] OK (非管理者ローカル): -TrustCertPath の管理者権限必須チェックを確認 (実ストア登録・削除は管理者 CI ランナーで実行)"
    }
    # WIN-SIGN-12: sign_minisign.ps1 の未設定・不正形式拒否・BOM なし入力・Base64 .sig 生成・異常終了時 cleanup 検証
    $msPayload = Join-Path $sandbox 'minisign_payload.bin'
    [System.IO.File]::WriteAllText($msPayload, 'yt-browser-minisign-test', $utf8NoBom)
    $msSigOut = Join-Path $sandbox 'minisign_payload.bin.sig'

    $res12a = Invoke-PsScript -ScriptPath $minisignScript -ScriptArgs @('-TargetFile', $msPayload, '-OutputSigFile', $msSigOut) -EnvOverrides @{
        TAURI_SIGNING_PRIVATE_KEY          = $null
        TAURI_SIGNING_PRIVATE_KEY_PASSWORD = $null
        RUNNER_TEMP                        = $isolatedRunnerTemp
    }
    if ($res12a.ExitCode -eq 0) {
        throw "[WIN-SIGN-12] sign_minisign.ps1 が TAURI_SIGNING_PRIVATE_KEY 未設定で成功しました。"
    }
    if ($res12a.Output -notmatch 'TAURI_SIGNING_PRIVATE_KEY') {
        throw "[WIN-SIGN-12] 未設定拒否エラーが想定外です: $($res12a.Output)"
    }

    $badKeyB64 = [Convert]::ToBase64String($utf8NoBom.GetBytes('not-a-minisign-key'))
    $res12b = Invoke-PsScript -ScriptPath $minisignScript -ScriptArgs @('-TargetFile', $msPayload, '-OutputSigFile', $msSigOut) -EnvOverrides @{
        TAURI_SIGNING_PRIVATE_KEY          = $badKeyB64
        TAURI_SIGNING_PRIVATE_KEY_PASSWORD = $null
        RUNNER_TEMP                        = $isolatedRunnerTemp
    }
    if ($res12b.ExitCode -eq 0) {
        throw "[WIN-SIGN-12] sign_minisign.ps1 が不正形式の鍵で成功しました。"
    }

    # 実署名パス（$workDir / signing.key / stdin.in / Base64 .sig / finally 削除）をオフライン決定論的に検証するモック CLI
    $mockMinisignExe = Join-Path $sandbox 'mock_minisign.exe'
    $mockMinisignSrc = @'
using System;
using System.IO;
using System.Text;

public class YtBrowserMockMinisign {
    public static int Main(string[] args) {
        bool hasS = false;
        bool hasG = false;
        bool hasH = false;
        bool hasW = false;
        string keyPath = null;
        string pubPath = null;
        string msgPath = null;
        string sigPath = null;
        for (int i = 0; i < args.Length; i++) {
            string a = args[i];
            if (a == "-S") { hasS = true; }
            else if (a == "-G") { hasG = true; }
            else if (a == "-H") { hasH = true; }
            else if (a == "-W") { hasW = true; }
            else if (a == "-s") { if (i + 1 < args.Length) { keyPath = args[++i]; } }
            else if (a == "-p") { if (i + 1 < args.Length) { pubPath = args[++i]; } }
            else if (a == "-m") { if (i + 1 < args.Length) { msgPath = args[++i]; } }
            else if (a == "-x") { if (i + 1 < args.Length) { sigPath = args[++i]; } }
        }
        if (hasG) {
            if (!hasW || string.IsNullOrEmpty(keyPath) || string.IsNullOrEmpty(pubPath)) {
                Console.Error.WriteLine("missing required minisign -G arguments");
                return 2;
            }
            string mockSec = "untrusted comment: minisign secret key\nRWRMockDryRunSecretKeyLine2==\n";
            string mockPub = "untrusted comment: minisign public key\nRWMockDryRunPublicKeyLine2==\n";
            File.WriteAllText(keyPath, mockSec, new UTF8Encoding(false));
            File.WriteAllText(pubPath, mockPub, new UTF8Encoding(false));
            // 実 minisign -G -W と同様に標準出力へメッセージを出すことで、
            // New-DryRunSigningMaterial が stdout を戻り値配列へ混入させないことを回帰検証する
            Console.WriteLine("The secret key was saved as " + keyPath + " - Keep it secret!");
            Console.WriteLine("The public key was saved as " + pubPath + " - That one can be public.");
            return 0;
        }
        if (!hasS || !hasH || string.IsNullOrEmpty(keyPath) || string.IsNullOrEmpty(msgPath) || string.IsNullOrEmpty(sigPath)) {
            Console.Error.WriteLine("missing required minisign arguments");
            return 2;
        }
        if (!File.Exists(keyPath) || !File.Exists(msgPath)) {
            Console.Error.WriteLine("missing key or target file");
            return 3;
        }
        byte[] stdinBytes;
        using (var ms = new MemoryStream()) {
            using (var s = Console.OpenStandardInput()) {
                s.CopyTo(ms);
            }
            stdinBytes = ms.ToArray();
        }
        if (stdinBytes.Length >= 3) {
            if (stdinBytes[0] == 0xEF) {
                if (stdinBytes[1] == 0xBB) {
                    if (stdinBytes[2] == 0xBF) {
                        Console.Error.WriteLine("UTF-8 BOM detected on stdin");
                        return 4;
                    }
                }
            }
        }
        string expectedPw = Environment.GetEnvironmentVariable("MOCK_MINISIGN_EXPECT_PW") ?? "";
        string actualStdin = Encoding.UTF8.GetString(stdinBytes);
        if (actualStdin != expectedPw + "\n") {
            Console.Error.WriteLine("unexpected stdin password payload");
            return 5;
        }
        string mode = Environment.GetEnvironmentVariable("MOCK_MINISIGN_MODE") ?? "ok";
        if (mode == "fail") {
            Console.Error.WriteLine("simulated minisign failure after key material write");
            return 1;
        }
        string fakeSig = "untrusted comment: signature from mock minisign\nRWMockSignatureLine2==\ntrusted comment: timestamp:1\nMockGlobalSignatureLine4==\n";
        File.WriteAllText(sigPath, fakeSig, new UTF8Encoding(false));
        return 0;
    }
}
'@
    Add-Type -TypeDefinition $mockMinisignSrc -OutputAssembly $mockMinisignExe -OutputType ConsoleApplication
    $validMockKey = "untrusted comment: minisign encrypted secret key`nRWRMockKeyBodyLine2==`n"
    $validMockKeyB64 = [Convert]::ToBase64String($utf8NoBom.GetBytes($validMockKey))

    $res12c = Invoke-PsScript -ScriptPath $minisignScript -ScriptArgs @('-TargetFile', $msPayload, '-OutputSigFile', $msSigOut, '-MinisignPath', $mockMinisignExe) -EnvOverrides @{
        TAURI_SIGNING_PRIVATE_KEY          = $validMockKeyB64
        TAURI_SIGNING_PRIVATE_KEY_PASSWORD = 'mock-pass-123'
        MOCK_MINISIGN_EXPECT_PW            = 'mock-pass-123'
        MOCK_MINISIGN_MODE                 = 'ok'
        RUNNER_TEMP                        = $isolatedRunnerTemp
    }
    if ($res12c.ExitCode -ne 0) {
        throw "[WIN-SIGN-12] モック minisign 正常署名に失敗しました: $($res12c.Output)"
    }
    if (-not (Test-Path -LiteralPath $msSigOut -PathType Leaf)) {
        throw "[WIN-SIGN-12] 署名ファイル $msSigOut が生成されていません。"
    }
    $decodedSigText = $utf8NoBom.GetString([Convert]::FromBase64String(([System.IO.File]::ReadAllText($msSigOut, $utf8NoBom)).Trim()))
    if ($decodedSigText -notmatch '^untrusted comment: signature from mock minisign\nRWMockSignatureLine2==\ntrusted comment: timestamp:1\nMockGlobalSignatureLine4==\n$') {
        throw "[WIN-SIGN-12] Base64 デコードした .sig 内容が期待と一致しません: $decodedSigText"
    }
    $leftoverMsOk = @(Get-ChildItem -LiteralPath $isolatedRunnerTemp -Filter 'minisign-*' -Directory -ErrorAction SilentlyContinue)
    if ($leftoverMsOk.Count -gt 0) {
        throw "[WIN-SIGN-12] sign_minisign.ps1 正常終了後に一時ディレクトリ minisign-* が残存しています。"
    }

    # 秘密鍵・パスワード一時ファイル作成後に minisign が失敗した場合でも finally が minisign-* を完全掃除すること
    $msSigFail = Join-Path $sandbox 'minisign_payload_fail.sig'
    $res12d = Invoke-PsScript -ScriptPath $minisignScript -ScriptArgs @('-TargetFile', $msPayload, '-OutputSigFile', $msSigFail, '-MinisignPath', $mockMinisignExe) -EnvOverrides @{
        TAURI_SIGNING_PRIVATE_KEY          = $validMockKeyB64
        TAURI_SIGNING_PRIVATE_KEY_PASSWORD = 'mock-pass-123'
        MOCK_MINISIGN_EXPECT_PW            = 'mock-pass-123'
        MOCK_MINISIGN_MODE                 = 'fail'
        RUNNER_TEMP                        = $isolatedRunnerTemp
    }
    if ($res12d.ExitCode -eq 0) {
        throw "[WIN-SIGN-12] モック minisign の異常終了時に sign_minisign.ps1 が成功しました。"
    }
    $leftoverMsFail = @(Get-ChildItem -LiteralPath $isolatedRunnerTemp -Filter 'minisign-*' -Directory -ErrorAction SilentlyContinue)
    if ($leftoverMsFail.Count -gt 0) {
        throw "[WIN-SIGN-12] sign_minisign.ps1 の秘密鍵書込後エラーで一時ディレクトリ minisign-* が残存しています。"
    }
    Write-Host "[WIN-SIGN-12] OK: sign_minisign.ps1 の拒否・BOM なし入力・Base64 .sig 生成・秘密一時領域掃除を確認"

    # WIN-SIGN-13: build_and_sign_windows.ps1 -DryRun の本番環境変数拒否と使い捨て鍵生成・EphemeralKeySet 通過検証
    $res13a = Invoke-PsScript -ScriptPath $buildScript -ScriptArgs @('-DryRun', '-MinisignPath', $mockMinisignExe) -EnvOverrides @{
        CODE_SIGN_PFX_BASE64               = $validKeyPfxB64
        CODE_SIGN_PFX_PASSWORD             = 'ci-valid-key-test'
        TAURI_SIGNING_PRIVATE_KEY          = $null
        TAURI_SIGNING_PRIVATE_KEY_PASSWORD = $null
        RUNNER_TEMP                        = $isolatedRunnerTemp
    }
    if ($res13a.ExitCode -eq 0) {
        throw "[WIN-SIGN-13] -DryRun に本番署名環境変数がある状態で成功しました。"
    }
    if ($res13a.Output -notmatch 'DryRun') {
        throw "[WIN-SIGN-13] -DryRun の本番環境変数拒否メッセージが想定外です: $($res13a.Output)"
    }

    $marker13b = Join-Path $sandbox 'import-called-13b.txt'
    $ghEnv13b = Join-Path $sandbox 'github-env-13b.txt'
    $res13b = Invoke-PsScript -ScriptPath $spyWrapper -ScriptArgs @('-TargetScript', $buildScript, '-MarkerPath', $marker13b, '-DryRun', '-MinisignPath', $mockMinisignExe) -EnvOverrides @{
        CODE_SIGN_PFX_BASE64               = $null
        CODE_SIGN_PFX_PASSWORD             = $null
        TAURI_SIGNING_PRIVATE_KEY          = $null
        TAURI_SIGNING_PRIVATE_KEY_PASSWORD = $null
        RUNNER_TEMP                        = $isolatedRunnerTemp
        GITHUB_ENV                         = $ghEnv13b
    }
    if ($res13b.ExitCode -eq 0) {
        throw "[WIN-SIGN-13] スパイ制御下の -DryRun テストが想定外に成功しました。"
    }
    if (-not (Test-Path -LiteralPath $marker13b) -or ($res13b.Output -notmatch 'UNEXPECTED_IMPORT_PFX_CERTIFICATE_CALLED')) {
        throw "[WIN-SIGN-13] -DryRun の使い捨て自己署名証明書が EphemeralKeySet 事前検証を通過してスパイへ到達しませんでした: $($res13b.Output)"
    }
    $leftoverDirs13 = @(Get-ChildItem -LiteralPath $isolatedRunnerTemp -Filter 'codesign-*' -Directory -ErrorAction SilentlyContinue)
    if ($leftoverDirs13.Count -gt 0) {
        throw "[WIN-SIGN-13] -DryRun 異常終了後に一時ディレクトリ codesign-* が残存しています。"
    }
    Write-Host "[WIN-SIGN-13] OK: -DryRun の本番環境変数拒否・使い捨て証明書/minisign鍵生成・EphemeralKeySet 通過・掃除を確認"

    # WIN-SIGN-14: build_local_native.ps1 の YTB_TWITCH_CLIENT_ID 優先順位・.env.local/.env 読込・値非出力・finally 復元検証
    function Get-Sha256Marker {
        param([string]$Value)
        if ($null -eq $Value) {
            return 'UNSET'
        }
        $sha = [System.Security.Cryptography.SHA256]::Create()
        try {
            $hash = $sha.ComputeHash($utf8NoBom.GetBytes($Value))
            return 'SHA256:' + ([System.BitConverter]::ToString($hash).Replace('-', '').ToLowerInvariant())
        } finally {
            $sha.Dispose()
        }
    }

    function Read-KeyValueMap {
        param([string]$Path)
        $map = @{}
        foreach ($line in [System.IO.File]::ReadAllLines($Path, $utf8NoBom)) {
            $idx = $line.IndexOf('=')
            if ($idx -gt 0) {
                $map[$line.Substring(0, $idx)] = $line.Substring($idx + 1)
            }
        }
        return $map
    }

    $localRepo = Join-Path $sandbox 'local-native-repo'
    $localScriptsDir = Join-Path $localRepo 'scripts'
    $fakeFfmpegDir = Join-Path $sandbox 'fake-ffmpeg'
    $fakeLibclangDir = Join-Path $sandbox 'fake-libclang'
    $mockCargoBin = Join-Path $sandbox 'mock-cargo-bin'
    New-Item -ItemType Directory -Path $localScriptsDir -Force | Out-Null
    New-Item -ItemType Directory -Path (Join-Path $fakeFfmpegDir 'bin') -Force | Out-Null
    New-Item -ItemType Directory -Path $fakeLibclangDir -Force | Out-Null
    New-Item -ItemType Directory -Path $mockCargoBin -Force | Out-Null

    $sandboxLocalBuild = Join-Path $localScriptsDir 'build_local_native.ps1'
    Copy-Item -LiteralPath (Join-Path $repoRoot 'scripts\build_local_native.ps1') -Destination $sandboxLocalBuild -Force

    $mockCargoExe = Join-Path $mockCargoBin 'cargo.exe'
    $mockCargoSrc = @'
using System;
using System.IO;
using System.Security.Cryptography;
using System.Text;

public class YtBrowserMockCargo {
    public static int Main(string[] args) {
        string outPath = Environment.GetEnvironmentVariable("MOCK_CARGO_OUT");
        string val = Environment.GetEnvironmentVariable("YTB_TWITCH_CLIENT_ID");
        string state;
        if (val == null) {
            state = "UNSET";
        } else {
            using (SHA256 sha = SHA256.Create()) {
                byte[] hash = sha.ComputeHash(new UTF8Encoding(false).GetBytes(val));
                state = "SHA256:" + BitConverter.ToString(hash).Replace("-", "").ToLowerInvariant();
            }
        }
        if (!string.IsNullOrEmpty(outPath)) {
            string content = "observed=" + state + "\nargs=" + string.Join(" ", args) + "\n";
            File.WriteAllText(outPath, content, new UTF8Encoding(false));
        }
        string exitText = Environment.GetEnvironmentVariable("MOCK_CARGO_EXIT");
        int exitCode = 0;
        if (!string.IsNullOrEmpty(exitText)) {
            int.TryParse(exitText, out exitCode);
        }
        return exitCode;
    }
}
'@
    Add-Type -TypeDefinition $mockCargoSrc -OutputAssembly $mockCargoExe -OutputType ConsoleApplication

    $localWrapper = Join-Path $sandbox 'run_local_native_case.ps1'
    $localWrapperSrc = @'
param(
    [Parameter(Mandatory = $true)][string]$TargetScript,
    [Parameter(Mandatory = $true)][string]$FfmpegDir,
    [Parameter(Mandatory = $true)][string]$LibclangPath,
    [Parameter(Mandatory = $true)][string]$ResultFile
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$utf8NoBom = [System.Text.UTF8Encoding]::new($false)
$threw = $false
$errMsg = ''
try {
    & $TargetScript -GenericCpu -Profile release -FfmpegDir $FfmpegDir -LibclangPath $LibclangPath
} catch {
    $threw = $true
    $errMsg = $_.Exception.Message
}
$afterVal = [Environment]::GetEnvironmentVariable('YTB_TWITCH_CLIENT_ID', 'Process')
if ($null -eq $afterVal) {
    $afterState = 'UNSET'
} else {
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $bytes = $sha.ComputeHash($utf8NoBom.GetBytes($afterVal))
        $afterState = 'SHA256:' + ([System.BitConverter]::ToString($bytes).Replace('-', '').ToLowerInvariant())
    } finally {
        $sha.Dispose()
    }
}
[System.IO.File]::WriteAllText($ResultFile, "threw=$threw`nafter=$afterState`nerror=$errMsg`n", $utf8NoBom)
if ($threw) {
    Write-Error $errMsg
    exit 1
}
exit 0
'@
    [System.IO.File]::WriteAllText($localWrapper, $localWrapperSrc, [System.Text.UTF8Encoding]::new($true))

    # 擬似 Client ID は静的リテラルを避けて実行時結合で生成する
    $cidEnv = 'mockcid_' + 'from_env_' + '01'
    $cidLocal = 'mockcid_' + 'from_local_' + '02'
    $cidDotEnv = 'mockcid_' + 'from_dotenv_' + '03'
    $allMockCids = @($cidEnv, $cidLocal, $cidDotEnv)
    $localEnvFile = Join-Path $localRepo '.env.local'
    $dotEnvFile = Join-Path $localRepo '.env'
    $testPathWithMock = "$mockCargoBin;$env:PATH"

    $cases14 = @(
        @{
            Name           = '14a-env-priority'
            InitialEnv     = $cidEnv
            LocalContent   = "YTB_TWITCH_CLIENT_ID=$cidLocal`n"
            LocalBom       = $false
            DotEnvContent  = "YTB_TWITCH_CLIENT_ID=$cidDotEnv`n"
            MockExit       = '0'
            ExpectExitZero = $true
            ExpectObserved = (Get-Sha256Marker $cidEnv)
            ExpectAfter    = (Get-Sha256Marker $cidEnv)
            ExpectLabel    = '環境変数'
        },
        @{
            Name           = '14b-dotenv-local-bom-export-quoted'
            InitialEnv     = $null
            LocalContent   = "# comment`nyt_other=ignored`nexport YTB_TWITCH_CLIENT_ID=`"$cidLocal`" # inline`n"
            LocalBom       = $true
            DotEnvContent  = "YTB_TWITCH_CLIENT_ID=$cidDotEnv`n"
            MockExit       = '0'
            ExpectExitZero = $true
            ExpectObserved = (Get-Sha256Marker $cidLocal)
            ExpectAfter    = 'UNSET'
            ExpectLabel    = '.env.local'
        },
        @{
            Name           = '14c-dotenv-fallback-single-quoted'
            InitialEnv     = $null
            LocalContent   = "YTB_TWITCH_CLIENT_ID=`n"
            LocalBom       = $false
            DotEnvContent  = "YTB_TWITCH_CLIENT_ID='$cidDotEnv'`n"
            MockExit       = '0'
            ExpectExitZero = $true
            ExpectObserved = (Get-Sha256Marker $cidDotEnv)
            ExpectAfter    = 'UNSET'
            ExpectLabel    = '.env'
        },
        @{
            Name           = '14d-all-unset'
            InitialEnv     = $null
            LocalContent   = $null
            LocalBom       = $false
            DotEnvContent  = $null
            MockExit       = '0'
            ExpectExitZero = $true
            ExpectObserved = 'UNSET'
            ExpectAfter    = 'UNSET'
            ExpectLabel    = '未設定'
        },
        @{
            Name           = '14e-restore-on-cargo-failure'
            InitialEnv     = $null
            LocalContent   = "YTB_TWITCH_CLIENT_ID=$cidLocal`n"
            LocalBom       = $false
            DotEnvContent  = $null
            MockExit       = '42'
            ExpectExitZero = $false
            ExpectObserved = (Get-Sha256Marker $cidLocal)
            ExpectAfter    = 'UNSET'
            ExpectLabel    = '.env.local'
        },
        @{
            Name           = '14f-whitespace-env-fallback-and-restore'
            InitialEnv     = '   '
            LocalContent   = "YTB_TWITCH_CLIENT_ID=$cidLocal`n"
            LocalBom       = $false
            DotEnvContent  = $null
            MockExit       = '0'
            ExpectExitZero = $true
            ExpectObserved = (Get-Sha256Marker $cidLocal)
            ExpectAfter    = (Get-Sha256Marker '   ')
            ExpectLabel    = '.env.local'
        }
    )

    foreach ($c in $cases14) {
        if ($null -eq $c.LocalContent) {
            if (Test-Path -LiteralPath $localEnvFile) { Remove-Item -LiteralPath $localEnvFile -Force }
        } else {
            $enc = if ($c.LocalBom) { [System.Text.UTF8Encoding]::new($true) } else { $utf8NoBom }
            [System.IO.File]::WriteAllText($localEnvFile, $c.LocalContent, $enc)
        }
        if ($null -eq $c.DotEnvContent) {
            if (Test-Path -LiteralPath $dotEnvFile) { Remove-Item -LiteralPath $dotEnvFile -Force }
        } else {
            [System.IO.File]::WriteAllText($dotEnvFile, $c.DotEnvContent, $utf8NoBom)
        }

        $cargoOut = Join-Path $sandbox ("mock-cargo-" + $c.Name + ".txt")
        $wrapOut = Join-Path $sandbox ("wrap-" + $c.Name + ".txt")
        $res14 = Invoke-PsScript -ScriptPath $localWrapper -ScriptArgs @(
            '-TargetScript', $sandboxLocalBuild,
            '-FfmpegDir', $fakeFfmpegDir,
            '-LibclangPath', $fakeLibclangDir,
            '-ResultFile', $wrapOut
        ) -EnvOverrides @{
            PATH                 = $testPathWithMock
            YTB_TWITCH_CLIENT_ID = $c.InitialEnv
            MOCK_CARGO_OUT       = $cargoOut
            MOCK_CARGO_EXIT      = $c.MockExit
        }

        if ($c.ExpectExitZero -and $res14.ExitCode -ne 0) {
            throw "[WIN-SIGN-14/$($c.Name)] 想定外の失敗 (exit=$($res14.ExitCode)): $($res14.Output)"
        }
        if (-not $c.ExpectExitZero -and $res14.ExitCode -eq 0) {
            throw "[WIN-SIGN-14/$($c.Name)] 失敗ケースが想定外に成功しました。"
        }
        foreach ($secretCid in $allMockCids) {
            if ($res14.Output.Contains($secretCid)) {
                throw "[WIN-SIGN-14/$($c.Name)] 出力へ YTB_TWITCH_CLIENT_ID の値が漏洩しています。"
            }
        }
        if (-not $res14.Output.Contains($c.ExpectLabel)) {
            throw "[WIN-SIGN-14/$($c.Name)] 期待する状態ラベル ($($c.ExpectLabel)) が出力に見当たりません: $($res14.Output)"
        }
        if (-not (Test-Path -LiteralPath $cargoOut -PathType Leaf)) {
            throw "[WIN-SIGN-14/$($c.Name)] モック cargo.exe が呼ばれていません。"
        }
        $cargoMap = Read-KeyValueMap -Path $cargoOut
        if ($cargoMap['observed'] -ne $c.ExpectObserved) {
            throw "[WIN-SIGN-14/$($c.Name)] cargo 観測値が一致しません (actual=$($cargoMap['observed']), expected=$($c.ExpectObserved))"
        }
        if (-not (Test-Path -LiteralPath $wrapOut -PathType Leaf)) {
            throw "[WIN-SIGN-14/$($c.Name)] ラッパー結果ファイルが生成されていません。"
        }
        $wrapMap = Read-KeyValueMap -Path $wrapOut
        if ($wrapMap['after'] -ne $c.ExpectAfter) {
            throw "[WIN-SIGN-14/$($c.Name)] finally 後の環境変数復元状態が一致しません (actual=$($wrapMap['after']), expected=$($c.ExpectAfter))"
        }
    }
    Write-Host "[WIN-SIGN-14] OK: build_local_native.ps1 の YTB_TWITCH_CLIENT_ID 優先・.env.local/.env 読込・値非出力・finally 復元 ($($cases14.Count) ケース) を確認"
} finally {
    if (Test-Path -LiteralPath $sandbox) {
        Remove-Item -LiteralPath $sandbox -Recurse -Force -ErrorAction SilentlyContinue
    }
}

# 意図的に失敗させた子プロセスの終了コードが GitHub Actions ステップ結果へ漏れないようリセットする
$global:LASTEXITCODE = 0
exit 0
