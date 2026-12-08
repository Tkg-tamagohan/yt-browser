; yt-browser Windows NSIS installer script (Per-user, x64)
;
; 必須マクロ引数:
;   /DAPP_VERSION=<semver>      例: 0.14.0
;   /DAPP_EXE=<path>            ビルド・署名済み yt-browser.exe のパス
;   /DICON_PATH=<path>          crates/ytb-gpui/assets/icon.ico のパス
;   /DOUT_FILE=<path>           出力セットアップ exe のパス
;
; 任意マクロ引数:
;   /DAPP_VI_VERSION=<a.b.c.d>  VIProductVersion 用 4 節バージョン（既定: ${APP_VERSION}.0）
;   /DSIGN_UNINST_SCRIPT=<path> !uninstfinalize で呼び出す sign_windows.ps1 のパス（省略時は署名なし）
;
; 対応実行時オプション（Phase 4-8c 互換）:
;   /S        サイレント導入・アンインストール（UI ダイアログ非表示）
;   /UPDATE   更新モード（既存 yt-browser.exe の終了・ロック解放を最大 15 秒待機してから上書き）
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
!ifndef UNINSTALL_REG_KEY
  !define UNINSTALL_REG_KEY "Software\Microsoft\Windows\CurrentVersion\Uninstall\${APP_NAME}"
!endif
!ifndef START_MENU_SHORTCUT
  !define START_MENU_SHORTCUT "$SMPROGRAMS\${APP_NAME}.lnk"
!endif

Name "${APP_NAME}"
OutFile "${OUT_FILE}"
InstallDir "$LOCALAPPDATA\${APP_NAME}"
InstallDirRegKey HKCU "${UNINSTALL_REG_KEY}" "InstallLocation"
BrandingText "${APP_NAME} ${APP_VERSION}"

!ifdef SIGN_UNINST_SCRIPT
  !uninstfinalize 'powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "${SIGN_UNINST_SCRIPT}" "%1"'
!endif

!include "MUI2.nsh"
!include "FileFunc.nsh"
!include "LogicLib.nsh"

!define MUI_ICON "${ICON_PATH}"
!define MUI_UNICON "${ICON_PATH}"
!define MUI_ABORTWARNING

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
Var RelaunchAfterInstall
Var HadBackup
Var CmdParams

Function .onInit
  StrCpy $IsUpdate "0"
  StrCpy $RelaunchAfterInstall "0"
  StrCpy $HadBackup "0"

  ${GetParameters} $CmdParams

  ClearErrors
  ${GetOptions} $CmdParams "/UPDATE" $R0
  ${IfNot} ${Errors}
    StrCpy $IsUpdate "1"
  ${EndIf}

  ClearErrors
  ${GetOptions} $CmdParams "/R" $R0
  ${IfNot} ${Errors}
    StrCpy $RelaunchAfterInstall "1"
  ${EndIf}
FunctionEnd

Section "Install"
  SetOutPath "$INSTDIR"

  ; 既存バイナリのロック解放待機（/UPDATE 時は最大 15 秒 = 30 回 x 500ms）
  ${If} ${FileExists} "$INSTDIR\${APP_EXE_NAME}"
    ${If} $IsUpdate == "1"
      StrCpy $R2 0
      ${Do}
        ClearErrors
        FileOpen $R1 "$INSTDIR\${APP_EXE_NAME}" a
        ${IfNot} ${Errors}
          FileClose $R1
          ${Break}
        ${EndIf}
        IntOp $R2 $R2 + 1
        ${If} $R2 >= 30
          DetailPrint "Existing ${APP_EXE_NAME} did not exit within 15 seconds."
          Abort "Existing ${APP_EXE_NAME} is still running. Please close it and try again."
        ${EndIf}
        Sleep 500
      ${Loop}
    ${EndIf}

    ; 上書き失敗時のロールバック用に既存バイナリを退避する
    Delete "$INSTDIR\${APP_EXE_NAME}.bak"
    ClearErrors
    Rename "$INSTDIR\${APP_EXE_NAME}" "$INSTDIR\${APP_EXE_NAME}.bak"
    ${IfNot} ${Errors}
      StrCpy $HadBackup "1"
    ${EndIf}
  ${EndIf}

  SetOverwrite on
  ClearErrors
  File "/oname=${APP_EXE_NAME}" "${APP_EXE}"
  ${If} ${Errors}
    ${If} $HadBackup == "1"
      Delete "$INSTDIR\${APP_EXE_NAME}"
      Rename "$INSTDIR\${APP_EXE_NAME}.bak" "$INSTDIR\${APP_EXE_NAME}"
    ${EndIf}
    Abort "Failed to write ${APP_EXE_NAME} to $INSTDIR."
  ${EndIf}

  ${If} $HadBackup == "1"
    Delete "$INSTDIR\${APP_EXE_NAME}.bak"
  ${EndIf}

  WriteUninstaller "$INSTDIR\uninstall.exe"

  CreateShortcut "${START_MENU_SHORTCUT}" "$INSTDIR\${APP_EXE_NAME}" "" "$INSTDIR\${APP_EXE_NAME}" 0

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
SectionEnd

Function .onInstSuccess
  ${If} $RelaunchAfterInstall == "1"
    Exec '"$INSTDIR\${APP_EXE_NAME}"'
  ${EndIf}
FunctionEnd

Section "Uninstall"
  ; ユーザーデータ（%APPDATA%\io.github.tkg-tamagohan.yt-browser）および
  ; ログ（%LOCALAPPDATA%\io.github.tkg-tamagohan.yt-browser\logs）は既定で一切削除しない。
  Delete "$INSTDIR\${APP_EXE_NAME}"
  Delete "$INSTDIR\${APP_EXE_NAME}.bak"
  Delete "$INSTDIR\uninstall.exe"
  Delete "${START_MENU_SHORTCUT}"
  RMDir "$INSTDIR"

  DeleteRegKey HKCU "${UNINSTALL_REG_KEY}"
SectionEnd