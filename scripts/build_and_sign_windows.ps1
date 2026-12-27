#Requires -Version 5.1
<#
.SYNOPSIS
release.yml の Windows GPUI ビルド・Authenticode 署名・NSIS パッケージング・検証・minisign 署名を実行する。

.DESCRIPTION
環境変数 CODE_SIGN_PFX_BASE64 / CODE_SIGN_PFX_PASSWORD / TAURI_SIGNING_PRIVATE_KEY を受け取り、
PFX の証明書数と秘密鍵有無をメモリ上（EphemeralKeySet）で事前検証してから Cert:\CurrentUser\My へ
非エクスポートでインポートする。ビルド開始前に PFX ファイルと PFX Secrets 環境変数を破棄し、
1) cargo build --release --locked -p ytb-gpui --bin yt-browser -p ytb-player --bin ytb-player
2) prepare_windows_licenses.py による $INSTDIR\licenses\ 同梱文書群生成と FFmpeg 共有 DLL 非署名確認
3) yt-browser.exe の Authenticode 署名（app キャプチャ）
4) ytb-player.exe の Authenticode 署名（player キャプチャ）
5) makensis による NSIS インストーラ生成（!uninstfinalize によるアンインストーラ署名・uninstaller キャプチャ）
6) *-setup.exe の Authenticode 署名（setup 記録）
7) verify_windows_signature.ps1 による 4 点（app / player / uninstaller / *-setup.exe）一括検証
8) sign_minisign.ps1 による既存 TAURI_SIGNING_PRIVATE_KEY 互換の *-setup.exe.sig 生成
を実行し、finally で証明書ストア・秘密環境変数・一時領域を確実に掃討する。
#>
param(
    [string]$MakensisPath = '',

    [string]$MinisignPath = '',

    [string]$FfmpegDir = '',

    [string]$PythonExe = '',

    [switch]$SkipCargoBuild,

    [switch]$SkipTrustCert,

    [switch]$DryRun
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

function Resolve-PythonExe {
    param([string]$ExplicitPath)
    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        if (-not (Test-Path -LiteralPath $ExplicitPath -PathType Leaf)) {
            throw "指定された PythonExe が見つかりません: $ExplicitPath"
        }
        return (Resolve-Path -LiteralPath $ExplicitPath).ProviderPath
    }
    foreach ($name in @('python.exe', 'python3.exe')) {
        $cmd = Get-Command $name -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($null -ne $cmd -and -not [string]::IsNullOrWhiteSpace($cmd.Source)) {
            return $cmd.Source
        }
    }
    throw "python.exe が見つかりません（Python 3.10+ を導入するか -PythonExe を指定してください）。"
}

function Resolve-FfmpegRoot {
    param(
        [string]$ExplicitPath,
        [Parameter(Mandatory = $true)]
        [string]$RepoRoot
    )
    $candidate = if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        $ExplicitPath
    } elseif (-not [string]::IsNullOrWhiteSpace($env:FFMPEG_DIR)) {
        $env:FFMPEG_DIR
    } else {
        Join-Path $RepoRoot '.ffmpeg-cache\windows\ffmpeg'
    }
    if (-not (Test-Path -LiteralPath $candidate -PathType Container)) {
        throw "FFmpeg ルートディレクトリが見つかりません: $candidate (scripts/download_ffmpeg.py を先に実行してください)"
    }
    return (Resolve-Path -LiteralPath $candidate).ProviderPath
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

function Resolve-DryRunMinisign {
    param(
        [string]$ExplicitPath,
        [Parameter(Mandatory = $true)]
        [string]$WorkDir
    )
    if (-not [string]::IsNullOrWhiteSpace($ExplicitPath)) {
        if (-not (Test-Path -LiteralPath $ExplicitPath -PathType Leaf)) {
            throw "指定された MinisignPath が見つかりません: $ExplicitPath"
        }
        return (Resolve-Path -LiteralPath $ExplicitPath).ProviderPath
    }

    $minisignVersion = '0.12'
    $minisignUrl = "https://github.com/jedisct1/minisign/releases/download/$minisignVersion/minisign-$minisignVersion-win64.zip"
    $minisignZipSha256 = '37B600344E20C19314B2E82813DB2BFDCC408B77B876F7727889DBD46D539479'
    $minisignExeSha256 = '5535BE9E4E123831EBE6EF324AAFE9DDE507015C176191F9E20C3AD60567F9E1'

    $cmd = Get-Command 'minisign.exe' -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if ($null -ne $cmd -and -not [string]::IsNullOrWhiteSpace($cmd.Source) -and (Test-Path -LiteralPath $cmd.Source -PathType Leaf)) {
        $pathHash = (Get-FileHash -LiteralPath $cmd.Source -Algorithm SHA256).Hash.ToUpperInvariant()
        if ($pathHash -eq $minisignExeSha256) {
            return $cmd.Source
        }
    }

    $zipPath = Join-Path $WorkDir "minisign-$minisignVersion-win64.zip"
    $extractDir = Join-Path $WorkDir 'minisign-dryrun-bin'
    Write-Host "dry-run 用に公式 minisign $minisignVersion (win64) を取得・SHA-256 検証します..."
    [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
    Invoke-WebRequest -Uri $minisignUrl -OutFile $zipPath -UseBasicParsing
    $actualHash = (Get-FileHash -LiteralPath $zipPath -Algorithm SHA256).Hash.ToUpperInvariant()
    if ($actualHash -ne $minisignZipSha256) {
        throw "minisign アーカイブの SHA-256 が一致しません (actual=$actualHash, expected=$minisignZipSha256)。"
    }
    Expand-Archive -LiteralPath $zipPath -DestinationPath $extractDir -Force
    $candidate = Join-Path $extractDir 'minisign-win64\x86_64\minisign.exe'
    if (-not (Test-Path -LiteralPath $candidate -PathType Leaf)) {
        throw "展開した minisign アーカイブ内に x86_64\minisign.exe が見つかりません。"
    }
    $exeHash = (Get-FileHash -LiteralPath $candidate -Algorithm SHA256).Hash.ToUpperInvariant()
    if ($exeHash -ne $minisignExeSha256) {
        throw "展開した minisign.exe の SHA-256 が一致しません (actual=$exeHash, expected=$minisignExeSha256)。"
    }
    return $candidate
}

function New-DryRunSigningMaterial {
    param(
        [Parameter(Mandatory = $true)]
        [string]$WorkDir,
        [string]$ExplicitMinisignPath = ''
    )
    $ephemeralPfxPassword = [guid]::NewGuid().ToString('N')
    $rsa = [System.Security.Cryptography.RSA]::Create(2048)
    $pfxBytes = $null
    try {
        $req = New-Object System.Security.Cryptography.X509Certificates.CertificateRequest(
            'CN=yt-browser-dry-run-ephemeral',
            $rsa,
            [System.Security.Cryptography.HashAlgorithmName]::SHA256,
            [System.Security.Cryptography.RSASignaturePadding]::Pkcs1
        )
        $req.CertificateExtensions.Add(
            (New-Object System.Security.Cryptography.X509Certificates.X509BasicConstraintsExtension $false, $false, 0, $false)
        )
        $req.CertificateExtensions.Add(
            (New-Object System.Security.Cryptography.X509Certificates.X509KeyUsageExtension (
                [System.Security.Cryptography.X509Certificates.X509KeyUsageFlags]::DigitalSignature
            ), $true)
        )
        $eku = New-Object System.Security.Cryptography.OidCollection
        [void]$eku.Add((New-Object System.Security.Cryptography.Oid '1.3.6.1.5.5.7.3.3'))
        $req.CertificateExtensions.Add(
            (New-Object System.Security.Cryptography.X509Certificates.X509EnhancedKeyUsageExtension $eku, $true)
        )
        $selfSigned = $req.CreateSelfSigned(
            [DateTimeOffset]::UtcNow.AddMinutes(-5),
            [DateTimeOffset]::UtcNow.AddHours(2)
        )
        try {
            $pfxBytes = $selfSigned.Export(
                [System.Security.Cryptography.X509Certificates.X509ContentType]::Pkcs12,
                $ephemeralPfxPassword
            )
        } finally {
            $selfSigned.Dispose()
        }
    } finally {
        $rsa.Dispose()
    }

    $resolvedMinisign = Resolve-DryRunMinisign -ExplicitPath $ExplicitMinisignPath -WorkDir $WorkDir
    $drySecPath = Join-Path $WorkDir 'dryrun_minisign.key'
    $dryPubPath = Join-Path $WorkDir 'dryrun_minisign.pub'
    $minisignKeyText = ''
    try {
        & $resolvedMinisign -G -W -f -s $drySecPath -p $dryPubPath | Out-Null
        if ($LASTEXITCODE -ne 0) {
            throw "dry-run 用 minisign 鍵生成が終了コード $LASTEXITCODE で失敗しました。"
        }
        if (-not (Test-Path -LiteralPath $drySecPath -PathType Leaf)) {
            throw "dry-run 用 minisign 秘密鍵が生成されませんでした: $drySecPath"
        }
        $minisignKeyText = [System.IO.File]::ReadAllText($drySecPath, $utf8NoBom)
    } finally {
        foreach ($tmpKeyFile in @($drySecPath, $dryPubPath)) {
            if (Test-Path -LiteralPath $tmpKeyFile -PathType Leaf) {
                $len = (Get-Item -LiteralPath $tmpKeyFile).Length
                if ($len -gt 0) {
                    [System.IO.File]::WriteAllBytes($tmpKeyFile, (New-Object byte[] $len))
                }
                Remove-Item -LiteralPath $tmpKeyFile -Force
            }
        }
    }

    return [pscustomobject]@{
        PfxBytes       = $pfxBytes
        PfxPassword    = $ephemeralPfxPassword
        MinisignKey    = $minisignKeyText
        MinisignExe    = $resolvedMinisign
    }
}

try {
    if ($DryRun) {
        $prodVars = @(
            'CODE_SIGN_PFX_BASE64',
            'CODE_SIGN_PFX_PASSWORD',
            'TAURI_SIGNING_PRIVATE_KEY',
            'TAURI_SIGNING_PRIVATE_KEY_PASSWORD'
        )
        $presentProdVars = @($prodVars | Where-Object { -not [string]::IsNullOrWhiteSpace([Environment]::GetEnvironmentVariable($_, 'Process')) })
        if ($presentProdVars.Count -gt 0) {
            throw "-DryRun モードでは本番署名環境変数 ($($presentProdVars -join ', ')) を設定できません。"
        }
    } else {
        if ([string]::IsNullOrWhiteSpace($env:CODE_SIGN_PFX_BASE64) -or [string]::IsNullOrWhiteSpace($env:CODE_SIGN_PFX_PASSWORD)) {
            throw "CODE_SIGN_PFX_BASE64 または CODE_SIGN_PFX_PASSWORD が未設定です。"
        }
        if ([string]::IsNullOrWhiteSpace($env:TAURI_SIGNING_PRIVATE_KEY)) {
            throw "TAURI_SIGNING_PRIVATE_KEY が未設定です。"
        }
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

    $effectiveMinisignPath = $MinisignPath
    if ($DryRun) {
        Write-Host "dry-run モード: 本番 Secrets を使わず使い捨て自己署名証明書とテスト minisign 鍵を生成します。"
        $dryMaterial = New-DryRunSigningMaterial -WorkDir $workDir -ExplicitMinisignPath $MinisignPath
        $pfxBytes = $dryMaterial.PfxBytes
        $pfxPassword = $dryMaterial.PfxPassword
        $minisignPrivateKey = $dryMaterial.MinisignKey
        $minisignPrivateKeyPassword = ''
        $effectiveMinisignPath = $dryMaterial.MinisignExe
    } else {
        $pfxBytes = [Convert]::FromBase64String($env:CODE_SIGN_PFX_BASE64.Trim())
        $pfxPassword = $env:CODE_SIGN_PFX_PASSWORD
        $minisignPrivateKey = $env:TAURI_SIGNING_PRIVATE_KEY
        $minisignPrivateKeyPassword = $env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD
    }

    try {
        # ストアへインポートする前に、メモリ上（EphemeralKeySet）で証明書数と秘密鍵を検証する
        $inspectCollection = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2Collection
        $ephemeralFlags = [System.Security.Cryptography.X509Certificates.X509KeyStorageFlags]::EphemeralKeySet
        try {
            $inspectCollection.Import($pfxBytes, $pfxPassword, $ephemeralFlags)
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
        if ($null -ne $pfxBytes) {
            [Array]::Clear($pfxBytes, 0, $pfxBytes.Length)
        }
    }

    $securePass = ConvertTo-SecureString -String $pfxPassword -AsPlainText -Force
    $pfxPassword = $null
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
    Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY -ErrorAction SilentlyContinue
    Remove-Item Env:TAURI_SIGNING_PRIVATE_KEY_PASSWORD -ErrorAction SilentlyContinue

    $repoRoot = (Get-Location).ProviderPath
    $signScript = Join-Path $repoRoot 'scripts\sign_windows.ps1'
    $verifyScript = Join-Path $repoRoot 'scripts\verify_windows_signature.ps1'
    $minisignScript = Join-Path $repoRoot 'scripts\sign_minisign.ps1'
    $licenseScript = Join-Path $repoRoot 'scripts\prepare_windows_licenses.py'
    $nsiScript = Join-Path $repoRoot 'installer\yt-browser.nsi'
    $iconPath = Join-Path $repoRoot 'crates\ytb-gpui\assets\icon.ico'
    $gpuiCargoToml = Join-Path $repoRoot 'crates\ytb-gpui\Cargo.toml'

    $makensisExe = Resolve-Makensis -ExplicitPath $MakensisPath
    $pythonPath = Resolve-PythonExe -ExplicitPath $PythonExe
    $resolvedFfmpegDir = Resolve-FfmpegRoot -ExplicitPath $FfmpegDir -RepoRoot $repoRoot
    $ffmpegBinDir = Join-Path $resolvedFfmpegDir 'bin'
    $requiredFfmpegDlls = @(
        'avcodec-63.dll',
        'avformat-63.dll',
        'avutil-61.dll',
        'swresample-7.dll',
        'swscale-10.dll'
    )
    foreach ($dllName in $requiredFfmpegDlls) {
        $dllPath = Join-Path $ffmpegBinDir $dllName
        if (-not (Test-Path -LiteralPath $dllPath -PathType Leaf)) {
            throw "同梱対象の FFmpeg 共有 DLL が見つかりません: $dllPath"
        }
        $dllSig = Get-AuthenticodeSignature -FilePath $dllPath
        if ($dllSig.Status -ne [System.Management.Automation.SignatureStatus]::NotSigned) {
            throw "同梱対象の FFmpeg 共有 DLL は未改変・非署名である必要があります ($dllName : Status=$($dllSig.Status))"
        }
    }

    $licensesDir = Join-Path $workDir 'licenses'
    $prevPythonUtf8 = $env:PYTHONUTF8
    try {
        $env:PYTHONUTF8 = '1'
        & $pythonPath $licenseScript --repo-root $repoRoot --ffmpeg-dir $resolvedFfmpegDir --output-dir $licensesDir
        if ($LASTEXITCODE -ne 0) {
            throw "prepare_windows_licenses.py が終了コード $LASTEXITCODE で失敗しました。"
        }
    } finally {
        if ($null -eq $prevPythonUtf8) {
            Remove-Item Env:PYTHONUTF8 -ErrorAction SilentlyContinue
        } else {
            $env:PYTHONUTF8 = $prevPythonUtf8
        }
    }

    $appVersion = Read-GpuiPackageVersion -CargoTomlPath $gpuiCargoToml
    $appViVersion = ConvertTo-FourPartVersion -Semver $appVersion

    $env:CODE_SIGN_CERT_THUMBPRINT = $thumbprint
    $env:CODE_SIGN_AUDIT_DIR = $auditDir
    $env:CODE_SIGN_CAPTURE_DIR = $captureDir

    Write-Host "GPUI Windows ビルドと 4 点 Authenticode 署名を開始します (Version=$appVersion, Thumbprint=$thumbprint)"
    if (-not $SkipCargoBuild) {
        # YTB_TWITCH_CLIENT_ID は yt-browser の option_env! ビルド時注入向けに消去せず引き継ぐ（値は出力しない）
        $hasTwitchClientId = -not [string]::IsNullOrWhiteSpace([Environment]::GetEnvironmentVariable('YTB_TWITCH_CLIENT_ID', 'Process'))
        Write-Host "ビルド時注入確認: YTB_TWITCH_CLIENT_ID 設定済み=$hasTwitchClientId"
        $prevFfmpegDirEnv = $env:FFMPEG_DIR
        $prevPathEnv = $env:PATH
        try {
            $env:FFMPEG_DIR = $resolvedFfmpegDir
            $env:PATH = "$ffmpegBinDir;$prevPathEnv"
            # ytb-gpui の build.rs は FFMPEG_DIR を参照しないため 1 回の cargo build へ統合する
            & cargo build --release --locked -p ytb-gpui --bin yt-browser -p ytb-player --bin ytb-player
            if ($LASTEXITCODE -ne 0) {
                throw "cargo build --release --locked -p ytb-gpui --bin yt-browser -p ytb-player --bin ytb-player が終了コード $LASTEXITCODE で失敗しました。"
            }
        } finally {
            if ($null -eq $prevFfmpegDirEnv) {
                Remove-Item Env:FFMPEG_DIR -ErrorAction SilentlyContinue
            } else {
                $env:FFMPEG_DIR = $prevFfmpegDirEnv
            }
            $env:PATH = $prevPathEnv
        }
    }

    $appExe = Join-Path $repoRoot 'target\release\yt-browser.exe'
    if (-not (Test-Path -LiteralPath $appExe -PathType Leaf)) {
        throw "ビルド済みバイナリが見つかりません: $appExe"
    }
    $playerExe = Join-Path $repoRoot 'target\release\ytb-player.exe'
    if (-not (Test-Path -LiteralPath $playerExe -PathType Leaf)) {
        throw "ビルド済みメディアワーカーが見つかりません: $playerExe"
    }

    # 1. アプリ本体 yt-browser.exe へ Authenticode 署名（sign_windows.ps1 が app として捕捉）
    & $signScript -TargetFile $appExe
    if ($LASTEXITCODE -ne 0) {
        throw "yt-browser.exe の Authenticode 署名が終了コード $LASTEXITCODE で失敗しました。"
    }

    # 2. メディアワーカー ytb-player.exe へ Authenticode 署名（sign_windows.ps1 が player として捕捉）
    & $signScript -TargetFile $playerExe
    if ($LASTEXITCODE -ne 0) {
        throw "ytb-player.exe の Authenticode 署名が終了コード $LASTEXITCODE で失敗しました。"
    }

    # 3. NSIS インストーラ生成（!uninstfinalize 経由で一時アンインストーラへ署名・捕捉）
    $nsisDir = Join-Path $repoRoot 'target\release\bundle\nsis'
    New-Item -ItemType Directory -Path $nsisDir -Force | Out-Null
    Get-ChildItem -Path $nsisDir -Filter '*-setup.exe*' -File -ErrorAction SilentlyContinue | Remove-Item -Force
    $setupExe = Join-Path $nsisDir ("yt-browser_" + $appVersion + "_x64-setup.exe")

    & $makensisExe /V3 /INPUTCHARSET UTF8 `
        "/DAPP_VERSION=$appVersion" `
        "/DAPP_VI_VERSION=$appViVersion" `
        "/DAPP_EXE=$appExe" `
        "/DPLAYER_EXE=$playerExe" `
        "/DFFMPEG_BIN_DIR=$ffmpegBinDir" `
        "/DLICENSES_DIR=$licensesDir" `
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

    # 4. 生成した *-setup.exe へ Authenticode 署名（setup として記録）
    & $signScript -TargetFile $setupExe
    if ($LASTEXITCODE -ne 0) {
        throw "NSIS セットアップの Authenticode 署名が終了コード $LASTEXITCODE で失敗しました。"
    }

    $nsisExes = @(Get-ChildItem -Path $nsisDir -Filter '*-setup.exe' -File -ErrorAction SilentlyContinue)
    if ($nsisExes.Count -eq 0) {
        throw "NSIS インストーラが見つかりません: $nsisDir"
    }

    # 5. 4 点監査検証（セットアップ exe + -AuditDir 経由の捕捉済み app / player / uninstaller）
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
        if (-not [string]::IsNullOrWhiteSpace($effectiveMinisignPath)) {
            $minisignArgs['MinisignPath'] = $effectiveMinisignPath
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