#Requires -Version 5.1
<#
.SYNOPSIS
release.yml の Windows GPUI ビルド・Authenticode 署名・NSIS パッケージング・検証・minisign 署名を実行する。

.DESCRIPTION
環境変数 CODE_SIGN_PFX_BASE64 / CODE_SIGN_PFX_PASSWORD / TAURI_SIGNING_PRIVATE_KEY を受け取り、
PFX の証明書数と秘密鍵有無をメモリ上（EphemeralKeySet）で事前検証してから Cert:\CurrentUser\My へ
非エクスポートでインポートする。ビルド開始前に PFX ファイルと PFX Secrets 環境変数を破棄し、
1) cargo build --release --locked -p ytb-gpui --bin yt-browser
2) yt-browser.exe の Authenticode 署名（app キャプチャ）
3) makensis による NSIS インストーラ生成（!uninstfinalize によるアンインストーラ署名・uninstaller キャプチャ）
4) *-setup.exe の Authenticode 署名
5) verify_windows_signature.ps1 による 3 点（app / uninstaller / *-setup.exe）一括検証
6) sign_minisign.ps1 による既存 TAURI_SIGNING_PRIVATE_KEY 互換の *-setup.exe.sig 生成
を実行し、finally で証明書ストア・秘密環境変数・一時領域を確実に掃討する。
#>
param(
    [string]$MakensisPath = '',

    [string]$MinisignPath = '',

    [switch]$SkipCargoBuild,

    [switch]$SkipTrustCert
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$utf8NoBom = [System.Text.UTF8Encoding]::new($false)
$workDir = ''
$pfxPath = ''
$importedThumbprints = @()

function Resolve-Makensis {
    param([string]$ExplicitPath)
    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        if (-not (Test-Path -LiteralPath $ExplicitPath -PathType Leaf)) {
            throw "指定された MakensisPath が見つかりません: $ExplicitPath"
        }
        return (Resolve-Path -LiteralPath $ExplicitPath).ProviderPath
    }
    $cmd = Get-Command 'makensis.exe' -ErrorAction SilentlyContinue
    if ($null -ne $cmd -and -not [string]::IsNullOrWhiteSpace($cmd.Source)) {
        return $cmd.Source
    }
    foreach ($candidate in @(
        'C:\Program Files (x86)\NSIS\makensis.exe',
        'C:\Program Files\NSIS\makensis.exe'
    )) {
        if (Test-Path -LiteralPath $candidate -PathType Leaf) {
            return $candidate
        }
    }
    throw "makensis.exe が見つかりません（NSIS を導入するか -MakensisPath を指定してください）。"
}

function Read-GpuiPackageVersion {
    param([string]$CargoTomlPath)
    if (-not (Test-Path -LiteralPath $CargoTomlPath -PathType Leaf)) {
        throw "Cargo.toml が見つかりません: $CargoTomlPath"
    }
    $lines = [System.IO.File]::ReadAllLines($CargoTomlPath, $utf8NoBom)
    foreach ($line in $lines) {
        if ($line -match '^version\s*=\s*"([^"]+)"\s*$') {
            return $Matches[1].Trim()
        }
    }
    throw "crates/ytb-gpui/Cargo.toml から version を読み取れません。"
}

function ConvertTo-FourPartVersion {
    param([string]$Semver)
    $core = ($Semver -split '[-+]')[0]
    $parts = @($core -split '\.')
    $major = if ($parts.Count -ge 1) { [int]$parts[0] } else { 0 }
    $minor = if ($parts.Count -ge 2) { [int]$parts[1] } else { 0 }
    $patch = if ($parts.Count -ge 3) { [int]$parts[2] } else { 0 }
    $build = if ($parts.Count -ge 4) { [int]$parts[3] } else { 0 }
    return "$major.$minor.$patch.$build"
}

try {
    if ([string]::IsNullOrWhiteSpace($env:CODE_SIGN_PFX_BASE64) -or [string]::IsNullOrWhiteSpace($env:CODE_SIGN_PFX_PASSWORD)) {
        throw "CODE_SIGN_PFX_BASE64 または CODE_SIGN_PFX_PASSWORD が未設定です。"
    }
    if ([string]::IsNullOrWhiteSpace($env:TAURI_SIGNING_PRIVATE_KEY)) {
        throw "TAURI_SIGNING_PRIVATE_KEY が未設定です。"
    }

    $tempRoot = if (-not [string]::IsNullOrWhiteSpace($env:RUNNER_TEMP)) {
        $env:RUNNER_TEMP
    } else {
        [System.IO.Path]::GetTempPath()
    }
    $workDir = Join-Path $tempRoot ("codesign-" + [guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $workDir -Force | Out-Null

    $auditDir = Join-Path $workDir 'sign-audit'
    $captureDir = Join-Path $workDir 'sign-capture'
    New-Item -ItemType Directory -Path $auditDir -Force | Out-Null
    New-Item -ItemType Directory -Path $captureDir -Force | Out-Null

    $pfxPath = Join-Path $workDir 'codesign.pfx'
    $cerPath = Join-Path $workDir 'codesign.cer'

    $pfxBytes = [Convert]::FromBase64String($env:CODE_SIGN_PFX_BASE64.Trim())
    try {
        # ストアへインポートする前に、メモリ上（EphemeralKeySet）で証明書数と秘密鍵を検証する
        $inspectCollection = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2Collection
        $ephemeralFlags = [System.Security.Cryptography.X509Certificates.X509KeyStorageFlags]::EphemeralKeySet
        try {
            $inspectCollection.Import($pfxBytes, $env:CODE_SIGN_PFX_PASSWORD, $ephemeralFlags)
            if ($inspectCollection.Count -ne 1) {
                throw "PFX 内の証明書数が想定外です ($($inspectCollection.Count) 件)。"
            }
            if (-not $inspectCollection[0].HasPrivateKey) {
                throw "PFX 内の証明書に秘密鍵が含まれていません (HasPrivateKey=False)。"
            }
        } finally {
            foreach ($certItem in $inspectCollection) {
                $certItem.Dispose()
            }
        }

        [System.IO.File]::WriteAllBytes($pfxPath, $pfxBytes)
    } finally {
        [Array]::Clear($pfxBytes, 0, $pfxBytes.Length)
    }

    $securePass = ConvertTo-SecureString -String $env:CODE_SIGN_PFX_PASSWORD -AsPlainText -Force
    $importedCerts = @(Import-PfxCertificate -FilePath $pfxPath -CertStoreLocation 'Cert:\CurrentUser\My' -Password $securePass)

    # 件数検証より先に全サムプリントを記録し、例外時でも finally と保険クリーンアップで全件削除する
    $importedThumbprints = @(
        $importedCerts |
            Where-Object { $null -ne $_ -and -not [string]::IsNullOrWhiteSpace($_.Thumbprint) } |
            ForEach-Object { $_.Thumbprint.ToUpperInvariant() } |
            Select-Object -Unique
    )
    if ($importedThumbprints.Count -gt 0 -and -not [string]::IsNullOrWhiteSpace($env:GITHUB_ENV)) {
        $envLines = "CODE_SIGN_CLEANUP_THUMBPRINTS=$($importedThumbprints -join ',')`n"
        if ($importedThumbprints.Count -eq 1) {
            $envLines += "CODE_SIGN_CLEANUP_THUMBPRINT=$($importedThumbprints[0])`n"
        }
        [System.IO.File]::AppendAllText($env:GITHUB_ENV, $envLines, $utf8NoBom)
    }

    if ($importedCerts.Count -ne 1) {
        throw "PFX 内の証明書数が想定外です ($($importedCerts.Count) 件)。"
    }
    $importedCert = $importedCerts[0]
    $thumbprint = $importedCert.Thumbprint.ToUpperInvariant()

    Export-Certificate -Cert $importedCert -FilePath $cerPath -Force | Out-Null

    # ビルド前に PFX ファイルと PFX Secrets 環境変数を破棄し、子プロセスへ渡さない
    $pfxLen = (Get-Item -LiteralPath $pfxPath).Length
    [System.IO.File]::WriteAllBytes($pfxPath, (New-Object byte[] $pfxLen))
    Remove-Item -LiteralPath $pfxPath -Force
    $securePass = $null
    Remove-Item Env:CODE_SIGN_PFX_BASE64 -ErrorAction SilentlyContinue
    Remove-Item Env:CODE_SIGN_PFX_PASSWORD -ErrorAction SilentlyContinue

    # minisign 秘密鍵は後段の署名ステップまでメモリ変数へ退避し、cargo / makensis 子プロセス環境から除去する
    $minisignPrivateKey = $env:TAURI_SIGNING_PRIVATE_KEY
    $minisignPrivateKeyPassword = $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD
    Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY -ErrorAction SilentlyContinue
    Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD -ErrorAction SilentlyContinue

    $repoRoot = (Get-Location).ProviderPath
    $signScript = Join-Path $repoRoot 'scripts\sign_windows.ps1'
    $verifyScript = Join-Path $repoRoot 'scripts\verify_windows_signature.ps1'
    $minisignScript = Join-Path $repoRoot 'scripts\sign_minisign.ps1'
    $nsiScript = Join-Path $repoRoot 'installer\yt-browser.nsi'
    $iconPath = Join-Path $repoRoot 'crates\ytb-gpui\assets\icon.ico'
    $gpuiCargoToml = Join-Path $repoRoot 'crates\ytb-gpui\Cargo.toml'

    $makensisExe = Resolve-Makensis -ExplicitPath $MakensisPath
    $appVersion = Read-GpuiPackageVersion -CargoTomlPath $gpuiCargoToml
    $appViVersion = ConvertTo-FourPartVersion -Semver $appVersion

    $env:CODE_SIGN_CERT_THUMBPRINT = $thumbprint
    $env:CODE_SIGN_AUDIT_DIR = $auditDir
    $env:CODE_SIGN_CAPTURE_DIR = $captureDir

    Write-Host "GPUI Windows ビルドと Authenticode 署名を開始します (Version=$appVersion, Thumbprint=$thumbprint)"
    if (-not $SkipCargoBuild) {
        & cargo build --release --locked -p ytb-gpui --bin yt-browser
        if ($LASTEXITCODE -ne 0) {
            throw "cargo build --release --locked -p ytb-gpui --bin yt-browser が終了コード $LASTEXITCODE で失敗しました。"
        }
    }

    $appExe = Join-Path $repoRoot 'target\release\yt-browser.exe'
    if (-not (Test-Path -LiteralPath $appExe -PathType Leaf)) {
        throw "ビルド済みバイナリが見つかりません: $appExe"
    }

    # 1. アプリ本体 yt-browser.exe へ Authenticode 署名（sign_windows.ps1 が app として捕捉）
    & $signScript -TargetFile $appExe
    if ($LASTEXITCODE -ne 0) {
        throw "yt-browser.exe の Authenticode 署名が終了コード $LASTEXITCODE で失敗しました。"
    }

    # 2. NSIS インストーラ生成（!uninstfinalize 経由で一時アンインストーラへ署名・捕捉）
    $nsisDir = Join-Path $repoRoot 'target\release\bundle\nsis'
    New-Item -ItemType Directory -Path $nsisDir -Force | Out-Null
    Get-ChildItem -Path $nsisDir -Filter '*-setup.exe*' -File -ErrorAction SilentlyContinue | Remove-Item -Force
    $setupExe = Join-Path $nsisDir ("yt-browser_" + $appVersion + "_x64-setup.exe")

    & $makensisExe /V3 /INPUTCHARSET UTF8 `
        "/DAPP_VERSION=$appVersion" `
        "/DAPP_VI_VERSION=$appViVersion" `
        "/DAPP_EXE=$appExe" `
        "/DICON_PATH=$iconPath" `
        "/DOUT_FILE=$setupExe" `
        "/DSIGN_UNINST_SCRIPT=$signScript" `
        $nsiScript
    if ($LASTEXITCODE -ne 0) {
        throw "makensis が終了コード $LASTEXITCODE で失敗しました。"
    }
    if (-not (Test-Path -LiteralPath $setupExe -PathType Leaf)) {
        throw "NSIS インストーラが生成されませんでした: $setupExe"
    }

    # 3. 生成した *-setup.exe へ Authenticode 署名
    & $signScript -TargetFile $setupExe
    if ($LASTEXITCODE -ne 0) {
        throw "NSIS セットアップの Authenticode 署名が終了コード $LASTEXITCODE で失敗しました。"
    }

    $nsisExes = @(Get-ChildItem -Path $nsisDir -Filter '*-setup.exe' -File -ErrorAction SilentlyContinue)
    if ($nsisExes.Count -eq 0) {
        throw "NSIS インストーラが見つかりません: $nsisDir"
    }

    # 4. 3 点監査検証（セットアップ exe + -AuditDir 経由の捕捉済み app / uninstaller）
    $verifyTargets = @($nsisExes | ForEach-Object { $_.FullName })
    $verifyArgs = @{
        TargetPaths        = $verifyTargets
        AuditDir           = $auditDir
        ExpectedThumbprint = $thumbprint
    }
    if (-not $SkipTrustCert) {
        $verifyArgs['TrustCertPath'] = $cerPath
    }
    & $verifyScript @verifyArgs
    if ($LASTEXITCODE -ne 0) {
        throw "verify_windows_signature.ps1 が終了コード $LASTEXITCODE で失敗しました。"
    }

    # 5. 既存 TAURI_SIGNING_PRIVATE_KEY 互換の minisign 署名（*.exe.sig）を生成
    $setupSig = "$setupExe.sig"
    $env:TAURI_SIGNING_PRIVATE_KEY = $minisignPrivateKey
    if ($null -ne $minisignPrivateKeyPassword) {
        $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD = $minisignPrivateKeyPassword
    }
    try {
        $minisignArgs = @{
            TargetFile    = $setupExe
            OutputSigFile = $setupSig
        }
        if (-not [string]::IsNullOrWhiteSpace($MinisignPath)) {
            $minisignArgs['MinisignPath'] = $MinisignPath
        }
        & $minisignScript @minisignArgs
        if ($LASTEXITCODE -ne 0) {
            throw "sign_minisign.ps1 が終了コード $LASTEXITCODE で失敗しました。"
        }
    } finally {
        $minisignPrivateKey = $null
        $minisignPrivateKeyPassword = $null
        Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY -ErrorAction SilentlyContinue
        Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD -ErrorAction SilentlyContinue
    }

    $nsisSigs = @(Get-ChildItem -Path $nsisDir -Filter '*.exe.sig' -File -ErrorAction SilentlyContinue)
    if ($nsisSigs.Count -eq 0) {
        throw "updater 用 minisign 署名 (*.exe.sig) が見つかりません: $nsisDir"
    }
} finally {
    Remove-Item Env:CODE_SIGN_PFX_BASE64 -ErrorAction SilentlyContinue
    Remove-Item Env:CODE_SIGN_PFX_PASSWORD -ErrorAction SilentlyContinue
    Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY -ErrorAction SilentlyContinue
    Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD -ErrorAction SilentlyContinue
    Remove-Item Env:CODE_SIGN_CERT_THUMBPRINT -ErrorAction SilentlyContinue
    Remove-Item Env:CODE_SIGN_AUDIT_DIR -ErrorAction SilentlyContinue
    Remove-Item Env:CODE_SIGN_CAPTURE_DIR -ErrorAction SilentlyContinue

    if (-not [string]::IsNullOrEmpty($pfxPath) -and (Test-Path -LiteralPath $pfxPath -PathType Leaf)) {
        try {
            $len = (Get-Item -LiteralPath $pfxPath).Length
            [System.IO.File]::WriteAllBytes($pfxPath, (New-Object byte[] $len))
            Remove-Item -LiteralPath $pfxPath -Force
        } catch {
            Write-Warning "一時 PFX の削除に失敗しました: $($_.Exception.Message)"
        }
    }

    if (-not [string]::IsNullOrEmpty($workDir) -and (Test-Path -LiteralPath $workDir)) {
        try {
            Remove-Item -LiteralPath $workDir -Recurse -Force
        } catch {
            Write-Warning "一時作業ディレクトリの削除に失敗しました: $($_.Exception.Message)"
        }
    }

    foreach ($tp in $importedThumbprints) {
        if ([string]::IsNullOrWhiteSpace($tp)) {
            continue
        }
        try {
            $myPath = "Cert:\CurrentUser\My\$tp"
            if (Test-Path -LiteralPath $myPath) {
                Remove-Item -LiteralPath $myPath -Force
            }
            if (Test-Path -LiteralPath $myPath) {
                & certutil.exe -user -delstore My $tp | Out-Null
            }
        } catch {
            Write-Warning "CurrentUser\My の一時証明書削除に失敗しました ($tp): $($_.Exception.Message)"
        }
    }
}

$global:LASTEXITCODE = 0