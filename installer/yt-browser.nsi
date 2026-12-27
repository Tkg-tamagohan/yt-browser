; yt-browser Windows NSIS installer script (Per-user, x64)
;
; 必須マクロ引数:
;   /DAPP_VERSION=<semver>      例: 0.15.1
;   /DAPP_EXE=<path>            ビルド・署名済み yt-browser.exe のパス
;   /DPLAYER_EXE=<path>         ビルド・署名済み ytb-player.exe のパス
;   /DFFMPEG_BIN_DIR=<path>     FFmpeg 9.1 LGPLv3 共有 DLL 群の格納ディレクトリ
;   /DLICENSES_DIR=<path>       prepare_windows_licenses.py が生成した licenses ディレクトリ
;   /DICON_PATH=<path>          crates/ytb-gpui/assets/icon.ico のパス
;   /DOUT_FILE=<path>           出力セットアップ exe のパス
;
; 任意マクロ引数:
;   /DAPP_VI_VERSION=<a.b.c.d>  VIProductVersion 用 4 節バージョン（既定: ${APP_VERSION}.0）
;   /DSIGN_UNINST_SCRIPT=<path> !uninstfinalize で呼び出す sign_windows.ps1 のパス（省略時は署名なし）
;   /DFFMPEG_AVCODEC_DLL=<name>     既定: avcodec-63.dll
;   /DFFMPEG_AVFORMAT_DLL=<name>    既定: avformat-63.dll
;   /DFFMPEG_AVUTIL_DLL=<name>      既定: avutil-61.dll
;   /DFFMPEG_SWRESAMPLE_DLL=<name>  既定: swresample-7.dll
;   /DFFMPEG_SWSCALE_DLL=<name>     既定: swscale-10.dll
;
; 対応実行時オプション（Phase 4-8c / 旧 Tauri 版 v0.14.0 互換）:
;   /S        サイレント導入・アンインストール（UI ダイアログ非表示）
;   /P        パッシブ導入（インストール先選択をスキップし進捗表示後に自動終了）
;   /UPDATE   更新モード（既存 yt-browser.exe / ytb-player.exe / FFmpeg DLL のロック解放を最大 15 秒待機してから上書き）
;   /R        インストール成功後に新 $INSTDIR\yt-browser.exe を自動起動

Unicode True
SetCompressor /SOLID lzma
RequestExecutionLevel user

!ifndef APP_VERSION
  !error "APP_VERSION macro must be defined (e.g. /DAPP_VERSION=0.14.0)"
!endif
!ifndef APP_EXE
  !error "APP_EXE macro must be defined (path to yt-browser.exe)"
!endif
!ifndef PLAYER_EXE
  !error "PLAYER_EXE macro must be defined (path to ytb-player.exe)"
!endif
!ifndef FFMPEG_BIN_DIR
  !error "FFMPEG_BIN_DIR macro must be defined (directory containing FFmpeg shared DLLs)"
!endif
!ifndef LICENSES_DIR
  !error "LICENSES_DIR macro must be defined (directory containing prepared license files)"
!endif
!ifndef ICON_PATH
  !error "ICON_PATH macro must be defined (path to icon.ico)"
!endif
!ifndef OUT_FILE
  !error "OUT_FILE macro must be defined (path to output setup exe)"
!endif
!ifndef APP_VI_VERSION
  !define APP_VI_VERSION "${APP_VERSION}.0"
!endif

!define APP_NAME "yt-browser"
!define APP_PUBLISHER "Tkg-tamagohan"
!define APP_EXE_NAME "yt-browser.exe"
!define PLAYER_EXE_NAME "ytb-player.exe"
!ifndef FFMPEG_AVCODEC_DLL
  !define FFMPEG_AVCODEC_DLL "avcodec-63.dll"
!endif
!ifndef FFMPEG_AVFORMAT_DLL
  !define FFMPEG_AVFORMAT_DLL "avformat-63.dll"
!endif
!ifndef FFMPEG_AVUTIL_DLL
  !define FFMPEG_AVUTIL_DLL "avutil-61.dll"
!endif
!ifndef FFMPEG_SWRESAMPLE_DLL
  !define FFMPEG_SWRESAMPLE_DLL "swresample-7.dll"
!endif
!ifndef FFMPEG_SWSCALE_DLL
  !define FFMPEG_SWSCALE_DLL "swscale-10.dll"
!endif
!ifndef UNINSTALL_REG_KEY
  !define UNINSTALL_REG_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}"
!endif
!ifndef START_MENU_SHORTCUT
  !define START_MENU_SHORTCUT "$SMPROGRAMS\${APP_NAME}.lnk"
  !define CLEANUP_LEGACY_START_MENU_SUBDIR
!endif

Name "${APP_NAME}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\${APP_NAME}"
InstallDirRegKey HKCU "${UNINSTALL_REG_KEY}" "InstallLocation"
BrandingText "${APP_NAME} ${APP_VERSION}"

!ifdef SIGN_UNINST_SCRIPT
  !uninstfinalize '%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "${SIGN_UNINST_SCRIPT}" "%1"' = 0
!endif

!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"

!define MUI_ICON "${ICON_PATH}"
!define MUI_UNICON "${ICON_PATH}"
!define MUI_ABORTWARNING

!define MUI_PAGE_CUSTOMFUNCTION_PRE DirectoryPagePre
!insertmacro MUI_PAGE_DIRECTORY
!insertmacro MUI_PAGE_INSTFILES

!insertmacro MUI_UNPAGE_CONFIRM
!insertmacro MUI_UNPAGE_INSTFILES

!insertmacro MUI_LANGUAGE "Japanese"
!insertmacro MUI_LANGUAGE "English"

VIProductVersion "${APP_VI_VERSION}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "ProductName" "${APP_NAME}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "CompanyName" "${APP_PUBLISHER}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "FileDescription" "${APP_NAME} Setup"
VIAddVersionKey /LANG=${LANG_ENGLISH} "FileVersion" "${APP_VERSION}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "ProductVersion" "${APP_VERSION}"
VIAddVersionKey /LANG=${LANG_ENGLISH} "LegalCopyright" "Copyright (c) ${APP_PUBLISHER}"

Var IsUpdate
Var IsPassive
Var RelaunchAfterInstall
Var HadBackup
Var WritePhaseStarted
Var LockedFlag
Var LockedFileName
Var CmdParams

!macro CheckFileUnlockedIfExists REL_PATH
  ${If} $LockedFlag == "0"
    ${If} ${FileExists} "$INSTDIR\${REL_PATH}"
      ClearErrors
      FileOpen $R1 "$INSTDIR\${REL_PATH}" a
      ${If} ${Errors}
        StrCpy $LockedFlag "1"
        StrCpy $LockedFileName "${REL_PATH}"
      ${Else}
        FileClose $R1
      ${EndIf}
    ${EndIf}
  ${EndIf}
!macroend

!macro CheckAllRuntimeFilesUnlocked
  StrCpy $LockedFlag "0"
  StrCpy $LockedFileName ""
  !insertmacro CheckFileUnlockedIfExists "${APP_EXE_NAME}"
  !insertmacro CheckFileUnlockedIfExists "${PLAYER_EXE_NAME}"
  !insertmacro CheckFileUnlockedIfExists "${FFMPEG_AVCODEC_DLL}"
  !insertmacro CheckFileUnlockedIfExists "${FFMPEG_AVFORMAT_DLL}"
  !insertmacro CheckFileUnlockedIfExists "${FFMPEG_AVUTIL_DLL}"
  !insertmacro CheckFileUnlockedIfExists "${FFMPEG_SWRESAMPLE_DLL}"
  !insertmacro CheckFileUnlockedIfExists "${FFMPEG_SWSCALE_DLL}"
  !insertmacro CheckFileUnlockedIfExists "uninstall.exe"
!macroend

!macro BackupExistingFile REL_PATH
  ; 本体不在で孤立残存した過去 .bak も無条件に掃除し、失敗時の誤復元や完了後の残留を防ぐ
  Delete "$INSTDIR\${REL_PATH}.bak"
  ${If} ${FileExists} "$INSTDIR\${REL_PATH}.bak"
    !insertmacro RollbackAllBundledFiles
    Abort "Existing ${REL_PATH}.bak is locked. Please close ${APP_NAME} and try again."
  ${EndIf}
  ${If} ${FileExists} "$INSTDIR\${REL_PATH}"
    ClearErrors
    Rename "$INSTDIR\${REL_PATH}" "$INSTDIR\${REL_PATH}.bak"
    ${If} ${Errors}
      !insertmacro RollbackAllBundledFiles
      Abort "Failed to back up existing ${REL_PATH}."
    ${EndIf}
    StrCpy $HadBackup "1"
  ${EndIf}
!macroend

!macro RestoreOrCleanFile REL_PATH
  ${If} $WritePhaseStarted == "1"
    ${If} ${FileExists} "$INSTDIR\${REL_PATH}.bak"
      Delete "$INSTDIR\${REL_PATH}"
      ClearErrors
      Rename "$INSTDIR\${REL_PATH}.bak" "$INSTDIR\${REL_PATH}"
    ${Else}
      Delete "$INSTDIR\${REL_PATH}"
    ${EndIf}
  ${Else}
    ; 退避フェーズ（WritePhaseStarted=0）中断時は、元の実ファイルが残っている項目は未退避のため
    ; 触れず、既に退避済み（元ファイル不在かつ .bak 存在）の項目だけを復元する。
    ${IfNot} ${FileExists} "$INSTDIR\${REL_PATH}"
      ${If} ${FileExists} "$INSTDIR\${REL_PATH}.bak"
        ClearErrors
        Rename "$INSTDIR\${REL_PATH}.bak" "$INSTDIR\${REL_PATH}"
      ${EndIf}
    ${EndIf}
  ${EndIf}
!macroend

!macro RollbackAllBundledFiles
  ${If} $HadBackup == "1"
  ${OrIf} $WritePhaseStarted == "1"
    !insertmacro RestoreOrCleanFile "${APP_EXE_NAME}"
    !insertmacro RestoreOrCleanFile "${PLAYER_EXE_NAME}"
    !insertmacro RestoreOrCleanFile "${FFMPEG_AVCODEC_DLL}"
    !insertmacro RestoreOrCleanFile "${FFMPEG_AVFORMAT_DLL}"
    !insertmacro RestoreOrCleanFile "${FFMPEG_AVUTIL_DLL}"
    !insertmacro RestoreOrCleanFile "${FFMPEG_SWRESAMPLE_DLL}"
    !insertmacro RestoreOrCleanFile "${FFMPEG_SWSCALE_DLL}"
    !insertmacro RestoreOrCleanFile "licenses\LICENSE-yt-browser.txt"
    !insertmacro RestoreOrCleanFile "licenses\LICENSE-ytb-player.txt"
    !insertmacro RestoreOrCleanFile "licenses\LGPL-3.0.txt"
    !insertmacro RestoreOrCleanFile "licenses\GPL-3.0.txt"
    !insertmacro RestoreOrCleanFile "licenses\Apache-2.0.txt"
    !insertmacro RestoreOrCleanFile "licenses\FFMPEG-NOTICE.txt"
    !insertmacro RestoreOrCleanFile "licenses\THIRD-PARTY-LICENSES.txt"
    ${If} $WritePhaseStarted == "1"
      SetOutPath "$INSTDIR"
      RMDir "$INSTDIR\licenses"
    ${EndIf}
    StrCpy $HadBackup "0"
    StrCpy $WritePhaseStarted "0"
  ${EndIf}
!macroend

!macro WriteBundledFile SRC_PATH DEST_NAME DISPLAY_REL
  ClearErrors
  File "/oname=${DEST_NAME}" "${SRC_PATH}"
  ${If} ${Errors}
    !insertmacro RollbackAllBundledFiles
    Abort "Failed to write ${DISPLAY_REL} to $INSTDIR."
  ${EndIf}
!macroend

Function .onInit
  StrCpy $IsUpdate "0"
  StrCpy $IsPassive "0"
  StrCpy $RelaunchAfterInstall "0"
  StrCpy $HadBackup "0"
  StrCpy $WritePhaseStarted "0"
  StrCpy $LockedFlag "0"
  StrCpy $LockedFileName ""

  ${GetParameters} $CmdParams

  ClearErrors
  ${GetOptions} $CmdParams "/UPDATE" $R0
  ${IfNot} ${Errors}
    StrCpy $IsUpdate "1"
  ${EndIf}

  ClearErrors
  ${GetOptions} $CmdParams "/P" $R0
  ${IfNot} ${Errors}
    StrCpy $IsPassive "1"
    SetAutoClose true
  ${EndIf}

  ClearErrors
  ${GetOptions} $CmdParams "/R" $R0
  ${IfNot} ${Errors}
    StrCpy $RelaunchAfterInstall "1"
  ${EndIf}
FunctionEnd

Function DirectoryPagePre
  ${If} $IsPassive == "1"
    Abort
  ${EndIf}
FunctionEnd

Section "Install"
  SetOutPath "$INSTDIR"

  ; 既存バイナリおよび FFmpeg 共有 DLL 群のロック確認
  ; （/UPDATE 時は全対象合算で最大 15 秒 = 30 回 x 500ms 待機、非 /UPDATE 時は即中断）
  ${If} $IsUpdate == "1"
    StrCpy $R2 0
    ${Do}
      !insertmacro CheckAllRuntimeFilesUnlocked
      ${If} $LockedFlag == "0"
        ${Break}
      ${EndIf}
      IntOp $R2 $R2 + 1
      ${If} $R2 >= 30
        DetailPrint "Existing $LockedFileName did not unlock within 15 seconds."
        Abort "Existing $LockedFileName is still in use. Please close ${APP_NAME} and try again."
      ${EndIf}
      Sleep 500
    ${Loop}
  ${Else}
    !insertmacro CheckAllRuntimeFilesUnlocked
    ${If} $LockedFlag == "1"
      DetailPrint "Existing $LockedFileName is still in use."
      Abort "Existing $LockedFileName is still in use. Please close ${APP_NAME} and try again."
    ${EndIf}
  ${EndIf}

  ; 上書き失敗時のロールバック用に全既存同梱物を .bak へ退避する
  !insertmacro BackupExistingFile "${APP_EXE_NAME}"
  !insertmacro BackupExistingFile "${PLAYER_EXE_NAME}"
  !insertmacro BackupExistingFile "${FFMPEG_AVCODEC_DLL}"
  !insertmacro BackupExistingFile "${FFMPEG_AVFORMAT_DLL}"
  !insertmacro BackupExistingFile "${FFMPEG_AVUTIL_DLL}"
  !insertmacro BackupExistingFile "${FFMPEG_SWRESAMPLE_DLL}"
  !insertmacro BackupExistingFile "${FFMPEG_SWSCALE_DLL}"
  !insertmacro BackupExistingFile "licenses\LICENSE-yt-browser.txt"
  !insertmacro BackupExistingFile "licenses\LICENSE-ytb-player.txt"
  !insertmacro BackupExistingFile "licenses\LGPL-3.0.txt"
  !insertmacro BackupExistingFile "licenses\GPL-3.0.txt"
  !insertmacro BackupExistingFile "licenses\Apache-2.0.txt"
  !insertmacro BackupExistingFile "licenses\FFMPEG-NOTICE.txt"
  !insertmacro BackupExistingFile "licenses\THIRD-PARTY-LICENSES.txt"

  ; SetOverwrite try を指定し、/S サイレント実行時の書込失敗でも即 Abort せず
  ; ${If} ${Errors} のロールバック分岐へ確実に到達させる（異常中断時は .onInstFailed でも復元）
  StrCpy $WritePhaseStarted "1"
  SetOverwrite try

  !insertmacro WriteBundledFile "${APP_EXE}" "${APP_EXE_NAME}" "${APP_EXE_NAME}"
  !insertmacro WriteBundledFile "${PLAYER_EXE}" "${PLAYER_EXE_NAME}" "${PLAYER_EXE_NAME}"
  !insertmacro WriteBundledFile "${FFMPEG_BIN_DIR}\${FFMPEG_AVCODEC_DLL}" "${FFMPEG_AVCODEC_DLL}" "${FFMPEG_AVCODEC_DLL}"
  !insertmacro WriteBundledFile "${FFMPEG_BIN_DIR}\${FFMPEG_AVFORMAT_DLL}" "${FFMPEG_AVFORMAT_DLL}" "${FFMPEG_AVFORMAT_DLL}"
  !insertmacro WriteBundledFile "${FFMPEG_BIN_DIR}\${FFMPEG_AVUTIL_DLL}" "${FFMPEG_AVUTIL_DLL}" "${FFMPEG_AVUTIL_DLL}"
  !insertmacro WriteBundledFile "${FFMPEG_BIN_DIR}\${FFMPEG_SWRESAMPLE_DLL}" "${FFMPEG_SWRESAMPLE_DLL}" "${FFMPEG_SWRESAMPLE_DLL}"
  !insertmacro WriteBundledFile "${FFMPEG_BIN_DIR}\${FFMPEG_SWSCALE_DLL}" "${FFMPEG_SWSCALE_DLL}" "${FFMPEG_SWSCALE_DLL}"

  SetOutPath "$INSTDIR\licenses"
  !insertmacro WriteBundledFile "${LICENSES_DIR}\LICENSE-yt-browser.txt" "LICENSE-yt-browser.txt" "licenses\LICENSE-yt-browser.txt"
  !insertmacro WriteBundledFile "${LICENSES_DIR}\LICENSE-ytb-player.txt" "LICENSE-ytb-player.txt" "licenses\LICENSE-ytb-player.txt"
  !insertmacro WriteBundledFile "${LICENSES_DIR}\LGPL-3.0.txt" "LGPL-3.0.txt" "licenses\LGPL-3.0.txt"
  !insertmacro WriteBundledFile "${LICENSES_DIR}\GPL-3.0.txt" "GPL-3.0.txt" "licenses\GPL-3.0.txt"
  !insertmacro WriteBundledFile "${LICENSES_DIR}\Apache-2.0.txt" "Apache-2.0.txt" "licenses\Apache-2.0.txt"
  !insertmacro WriteBundledFile "${LICENSES_DIR}\FFMPEG-NOTICE.txt" "FFMPEG-NOTICE.txt" "licenses\FFMPEG-NOTICE.txt"
  !insertmacro WriteBundledFile "${LICENSES_DIR}\THIRD-PARTY-LICENSES.txt" "THIRD-PARTY-LICENSES.txt" "licenses\THIRD-PARTY-LICENSES.txt"

  SetOutPath "$INSTDIR"
  SetOverwrite on

  ClearErrors
  WriteUninstaller "$INSTDIR\uninstall.exe"
  ${If} ${Errors}
    !insertmacro RollbackAllBundledFiles
    Abort "Failed to write uninstall.exe to $INSTDIR."
  ${EndIf}

  ClearErrors
  CreateShortcut "${START_MENU_SHORTCUT}" "$INSTDIR\${APP_EXE_NAME}" "" "$INSTDIR\${APP_EXE_NAME}" 0
  ${If} ${Errors}
    DetailPrint "Warning: Failed to create Start Menu shortcut: ${START_MENU_SHORTCUT}"
  ${EndIf}
!ifdef CLEANUP_LEGACY_START_MENU_SUBDIR
  ; 旧版がサブフォルダにショートカットを作成していた場合の残骸のみ空フォルダ条件で整理する
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"
!endif

  ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
  IntFmt $0 "0x%08X" $0

  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "DisplayName" "${APP_NAME}"
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "DisplayVersion" "${APP_VERSION}"
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "Publisher" "${APP_PUBLISHER}"
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "DisplayIcon" "$INSTDIR\${APP_EXE_NAME},0"
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "UninstallString" '"$INSTDIR\uninstall.exe"'
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "QuietUninstallString" '"$INSTDIR\uninstall.exe" /S'
  WriteRegStr HKCU "${UNINSTALL_REG_KEY}" "InstallLocation" "$INSTDIR"
  WriteRegDWORD HKCU "${UNINSTALL_REG_KEY}" "NoModify" 1
  WriteRegDWORD HKCU "${UNINSTALL_REG_KEY}" "NoRepair" 1
  WriteRegDWORD HKCU "${UNINSTALL_REG_KEY}" "EstimatedSize" "$0"

  ; WriteUninstaller 等の全書込完了後にのみバックアップを破棄し、失敗時は .onInstFailed へ復元を委ねる
  ${If} $HadBackup == "1"
    Delete "$INSTDIR\${APP_EXE_NAME}.bak"
    Delete "$INSTDIR\${PLAYER_EXE_NAME}.bak"
    Delete "$INSTDIR\${FFMPEG_AVCODEC_DLL}.bak"
    Delete "$INSTDIR\${FFMPEG_AVFORMAT_DLL}.bak"
    Delete "$INSTDIR\${FFMPEG_AVUTIL_DLL}.bak"
    Delete "$INSTDIR\${FFMPEG_SWRESAMPLE_DLL}.bak"
    Delete "$INSTDIR\${FFMPEG_SWSCALE_DLL}.bak"
    Delete "$INSTDIR\licenses\LICENSE-yt-browser.txt.bak"
    Delete "$INSTDIR\licenses\LICENSE-ytb-player.txt.bak"
    Delete "$INSTDIR\licenses\LGPL-3.0.txt.bak"
    Delete "$INSTDIR\licenses\GPL-3.0.txt.bak"
    Delete "$INSTDIR\licenses\Apache-2.0.txt.bak"
    Delete "$INSTDIR\licenses\FFMPEG-NOTICE.txt.bak"
    Delete "$INSTDIR\licenses\THIRD-PARTY-LICENSES.txt.bak"
    ; PRG-002 契約: 上書き更新時は .bak 削除前の GetSize が新旧二重計上となるため削除直後に実サイズへ再計算する。
    ; 併せて CheckAllRuntimeFilesUnlocked の uninstall.exe 包含・孤立 .bak 削除・Abort 直前ロールバックを SC-10 で検証する。
    ${GetSize} "$INSTDIR" "/S=0K" $0 $1 $2
    IntFmt $0 "0x%08X" $0
    WriteRegDWORD HKCU "${UNINSTALL_REG_KEY}" "EstimatedSize" "$0"
    StrCpy $HadBackup "0"
  ${EndIf}
  StrCpy $WritePhaseStarted "0"
SectionEnd

Function .onInstSuccess
  ${If} $RelaunchAfterInstall == "1"
    Exec '"$INSTDIR\${APP_EXE_NAME}"'
  ${EndIf}
FunctionEnd

Function .onInstFailed
  !insertmacro RollbackAllBundledFiles
FunctionEnd

!macro UnCheckFileUnlocked REL_PATH
  ${If} ${FileExists} "$INSTDIR\${REL_PATH}"
    ClearErrors
    FileOpen $R1 "$INSTDIR\${REL_PATH}" a
    ${If} ${Errors}
      DetailPrint "Existing ${REL_PATH} is still in use."
      Abort "Existing ${REL_PATH} is still in use. Please close ${APP_NAME} and try again."
    ${EndIf}
    FileClose $R1
  ${EndIf}
!macroend

!macro UnDeleteAndVerify REL_PATH
  Delete "$INSTDIR\${REL_PATH}"
  ${If} ${FileExists} "$INSTDIR\${REL_PATH}"
    Abort "Failed to delete ${REL_PATH}. Please close ${APP_NAME} and try again."
  ${EndIf}
  Delete "$INSTDIR\${REL_PATH}.bak"
  ${If} ${FileExists} "$INSTDIR\${REL_PATH}.bak"
    Abort "Failed to delete ${REL_PATH}.bak. Please close ${APP_NAME} and try again."
  ${EndIf}
!macroend

Section "Uninstall"
  ; ユーザーデータ（%APPDATA%\io.github.tkg-tamagohan.yt-browser）および
  ; ログ（%LOCALAPPDATA%\io.github.tkg-tamagohan.yt-browser\logs）は既定で一切削除しない。
  ; 実行中バイナリや使用中 DLL が残ったままアンインストーラやレジストリだけ消える状態を防ぐため、
  ; 先に全実行バイナリ・FFmpeg 共有 DLL のロック検査を行い、全同梱物の削除成功を確認してから
  ; アンインストーラ・ショートカット・登録を削除する（ディレクトリ再帰削除は使用しない）。
  ${If} ${FileExists} "$INSTDIR\${APP_EXE_NAME}"
    ClearErrors
    FileOpen $R1 "$INSTDIR\${APP_EXE_NAME}" a
    ${If} ${Errors}
      DetailPrint "Existing ${APP_EXE_NAME} is still running."
      Abort "Existing ${APP_EXE_NAME} is still running. Please close it and try again."
    ${EndIf}
    FileClose $R1
  ${EndIf}
  !insertmacro UnCheckFileUnlocked "${PLAYER_EXE_NAME}"
  !insertmacro UnCheckFileUnlocked "${FFMPEG_AVCODEC_DLL}"
  !insertmacro UnCheckFileUnlocked "${FFMPEG_AVFORMAT_DLL}"
  !insertmacro UnCheckFileUnlocked "${FFMPEG_AVUTIL_DLL}"
  !insertmacro UnCheckFileUnlocked "${FFMPEG_SWRESAMPLE_DLL}"
  !insertmacro UnCheckFileUnlocked "${FFMPEG_SWSCALE_DLL}"

  Delete "$INSTDIR\${APP_EXE_NAME}"
  ${If} ${FileExists} "$INSTDIR\${APP_EXE_NAME}"
    Abort "Failed to delete ${APP_EXE_NAME}. Please close it and try again."
  ${EndIf}
  Delete "$INSTDIR\${APP_EXE_NAME}.bak"
  ${If} ${FileExists} "$INSTDIR\${APP_EXE_NAME}.bak"
    Abort "Failed to delete ${APP_EXE_NAME}.bak. Please close ${APP_EXE_NAME} and try again."
  ${EndIf}

  !insertmacro UnDeleteAndVerify "${PLAYER_EXE_NAME}"
  !insertmacro UnDeleteAndVerify "${FFMPEG_AVCODEC_DLL}"
  !insertmacro UnDeleteAndVerify "${FFMPEG_AVFORMAT_DLL}"
  !insertmacro UnDeleteAndVerify "${FFMPEG_AVUTIL_DLL}"
  !insertmacro UnDeleteAndVerify "${FFMPEG_SWRESAMPLE_DLL}"
  !insertmacro UnDeleteAndVerify "${FFMPEG_SWSCALE_DLL}"

  !insertmacro UnDeleteAndVerify "licenses\LICENSE-yt-browser.txt"
  !insertmacro UnDeleteAndVerify "licenses\LICENSE-ytb-player.txt"
  !insertmacro UnDeleteAndVerify "licenses\LGPL-3.0.txt"
  !insertmacro UnDeleteAndVerify "licenses\GPL-3.0.txt"
  !insertmacro UnDeleteAndVerify "licenses\Apache-2.0.txt"
  !insertmacro UnDeleteAndVerify "licenses\FFMPEG-NOTICE.txt"
  !insertmacro UnDeleteAndVerify "licenses\THIRD-PARTY-LICENSES.txt"
  SetOutPath "$INSTDIR"
  RMDir "$INSTDIR\licenses"

  Delete "$INSTDIR\uninstall.exe"
  Delete "${START_MENU_SHORTCUT}"
!ifdef CLEANUP_LEGACY_START_MENU_SUBDIR
  Delete "$SMPROGRAMS\${APP_NAME}\${APP_NAME}.lnk"
  RMDir "$SMPROGRAMS\${APP_NAME}"
!endif
  SetOutPath "$TEMP"
  RMDir "$INSTDIR"

  DeleteRegKey HKCU "${UNINSTALL_REG_KEY}"
  ; アプリが起動時に登録する URL スキームおよび Native Messaging Host キーを削除する（%APPDATA% とログは保持）
  DeleteRegKey HKCU "Software\Classes\yt-browser"
  DeleteRegKey HKCU "Software\Google\Chrome\NativeMessagingHosts\io.github.tkg_tamagohan.yt_browser"
  DeleteRegKey HKCU "Software\Microsoft\Edge\NativeMessagingHosts\io.github.tkg_tamagohan.yt_browser"
  DeleteRegKey HKCU "Software\Chromium\NativeMessagingHosts\io.github.tkg_tamagohan.yt_browser"
SectionEnd